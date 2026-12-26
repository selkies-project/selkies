/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Bulk messages out of datagrams: the shards of each put together, the lost ones rebuilt from
//! its parity, and what the parity does not cover asked for again ([`crate::repair`] cuts them).
//!
//! Every field of a shard is the peer's word. Nothing is set aside for what a header announces, only
//! for the shards that came, and [`HELD_MAX`] bounds those of all messages together, the tables they
//! are sorted into among them.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use bytes::Bytes;

use crate::repair::{BLOCK_MAX, OPCODE_SHARD, PARITY_MAX, PLACE_AT, SHARD_HEADER, coefficient};

/// How long a shard may run behind those sent after it before it counts as lost.
const REORDER: Duration = Duration::from_millis(4);
/// The largest message taken in shards.
pub const MESSAGE_MAX: usize = 32 * 1024 * 1024;
/// The messages put together at once; past it a peer sends nonsense.
const MESSAGES_MAX: u32 = 512;
/// What a place in a block's table takes, and a block in a message's.
const PLACE: usize = size_of::<Option<Bytes>>();
const BLOCK: usize = size_of::<Option<Block>>();
/// The bytes held for messages that are not whole yet.
pub const HELD_MAX: usize = 64 * 1024 * 1024;
/// The path's round trip until a shard says it.
const ROUND_TRIP: Duration = Duration::from_millis(100);

/// Why nothing more can come of a peer's shards.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum JoinError {
    #[error("more messages missing in a row than are put together")]
    Behind,
    #[error("more shards held than any stream needs")]
    Full,
}

/// One block of a message being put together.
#[derive(Debug)]
struct Block {
    /// The data shards by place, and the parity shards that came with their numbers.
    data: Vec<Option<Bytes>>,
    parity: Vec<(usize, Bytes)>,
    /// The data shards that came, and the parity shards that were sent.
    came: usize,
    extra: usize,
    /// The places up to the furthest that came: what is missing of them is lost or late.
    reached: usize,
    whole: bool,
}

/// A message being put together.
#[derive(Debug)]
struct Message {
    controls: u32,
    /// `None` until a shard of it came.
    length: Option<usize>,
    blocks: Vec<Option<Block>>,
    held: usize,
    /// When its last shard came, and when what is missing was last asked for.
    at: Instant,
    asked: Option<Instant>,
    asks: usize,
}

/// A message that is whole.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Whole {
    pub number: u32,
    pub controls: u32,
    pub data: Bytes,
}

/// What is missing of a message: the block and the place of each shard, none for all of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Missing {
    pub number: u32,
    pub places: Vec<[u8; 2]>,
}

/// Puts messages together from their shards, in whatever order these come.
#[derive(Debug)]
pub struct Joiner {
    /// Those expected and not whole yet, by their number.
    messages: BTreeMap<u32, Message>,
    held: usize,
    /// The first number nothing was seen of.
    next: u32,
    /// The first number not known to be sent whole.
    sent: u32,
    /// The path's round trip as the server's QUIC last measured it.
    round_trip: Duration,
    /// Shards a parity shard stood in for, and shards asked for again.
    pub rebuilt: u64,
    pub again: u64,
}

impl Default for Joiner {
    fn default() -> Joiner {
        Joiner {
            messages: BTreeMap::new(),
            held: 0,
            next: 0,
            sent: 0,
            round_trip: ROUND_TRIP,
            rebuilt: 0,
            again: 0,
        }
    }
}

/// How far count `a` is past count `b`, both of which wrap.
pub(crate) fn past(a: u32, b: u32) -> i32 {
    a.wrapping_sub(b) as i32
}

impl Joiner {
    /// Whether any message waits for shards: what [`Joiner::missing`] is asked for then.
    pub fn waits(&self) -> bool {
        !self.messages.is_empty()
    }

    /// Take one datagram that begins with [`OPCODE_SHARD`]; the message it made whole, if it did.
    /// One that is no shard is let go.
    pub fn push(&mut self, datagram: &Bytes, now: Instant) -> Result<Option<Whole>, JoinError> {
        let Some(head) = datagram.first_chunk::<SHARD_HEADER>() else {
            return Ok(None);
        };
        let word =
            |at: usize| u32::from_be_bytes([head[at], head[at + 1], head[at + 2], head[at + 3]]);
        let (number, controls, length) = (word(1), word(5), word(9) as usize);
        let at = PLACE_AT;
        let [block, place, have, extra] =
            [head[at], head[at + 1], head[at + 2], head[at + 3]].map(usize::from);
        let sane = head[0] == OPCODE_SHARD
            && datagram.len() > SHARD_HEADER
            && (1..=BLOCK_MAX).contains(&have)
            && extra <= PARITY_MAX
            && place < have + extra
            && length <= MESSAGE_MAX;
        if !sane {
            return Ok(None);
        }
        self.expect(number, now)?;
        let Some(message) = self.messages.get_mut(&number) else {
            return Ok(None);
        };
        self.round_trip =
            Duration::from_millis(u64::from(u16::from_be_bytes([head[17], head[18]])));
        message.at = now;
        if *message.length.get_or_insert(length) != length {
            return Ok(None);
        }
        message.controls = controls;
        let mut size = 0;
        if message.blocks.len() <= block {
            size += (block + 1 - message.blocks.len()) * BLOCK;
            message.blocks.resize_with(block + 1, || None);
        }
        if message.blocks[block].is_none() {
            size += have * PLACE;
        }
        // Counted before a shard can be let go: its tables are there all the same.
        message.held += size;
        self.held += size;
        let slot = message.blocks[block].get_or_insert_with(|| Block {
            data: vec![None; have],
            parity: Vec::new(),
            came: 0,
            extra,
            reached: 0,
            whole: false,
        });
        if slot.whole || slot.data.len() != have || slot.extra != extra {
            return Ok(None);
        }
        slot.reached = slot.reached.max(place + 1);
        let bytes = datagram.slice(SHARD_HEADER..);
        // The shard keeps all of its datagram.
        let size = datagram.len();
        if let Some(lost) = slot.data.get_mut(place) {
            if lost.is_some() {
                return Ok(None);
            }
            *lost = Some(bytes);
            slot.came += 1;
        } else {
            if slot.parity.iter().any(|(p, _)| *p == place - have) {
                return Ok(None);
            }
            slot.parity.push((place - have, bytes));
        }
        message.held += size;
        self.held += size;
        if slot.came + slot.parity.len() < have {
            return if self.held > HELD_MAX {
                Err(JoinError::Full)
            } else {
                Ok(None)
            };
        }
        self.rebuilt += (have - slot.came) as u64;
        if !rebuild(&mut slot.data, &slot.parity) {
            return Ok(None);
        }
        slot.whole = true;
        slot.parity = Vec::new();
        let Some(data) = finish(message) else {
            return Ok(None);
        };
        self.forget(number);
        Ok(Some(Whole {
            number,
            controls,
            data,
        }))
    }

    /// Drop a message that came whole another way.
    pub fn done(&mut self, number: u32, now: Instant) -> Result<(), JoinError> {
        self.expect(number, now)?;
        self.forget(number);
        Ok(())
    }

    /// The server has sent all messages before `mark`, and none since.
    pub fn sent(&mut self, mark: u32, now: Instant) -> Result<(), JoinError> {
        if past(mark, self.sent) <= 0 {
            return Ok(());
        }
        self.sent = mark;
        self.expect(mark.wrapping_sub(1), now)
    }

    fn forget(&mut self, number: u32) {
        if let Some(message) = self.messages.remove(&number) {
            self.held -= message.held;
        }
    }

    /// Expect every message up to `number`, which all were sent: those of which nothing comes are
    /// missing whole.
    fn expect(&mut self, number: u32, now: Instant) -> Result<(), JoinError> {
        let ahead = past(number, self.next);
        if ahead < 0 {
            return Ok(());
        }
        let ahead = ahead as u32 + 1;
        if ahead > MESSAGES_MAX || self.messages.len() as u32 + ahead > 2 * MESSAGES_MAX {
            return Err(JoinError::Behind);
        }
        for _ in 0..ahead {
            let message = Message {
                controls: 0,
                length: None,
                blocks: Vec::new(),
                held: 0,
                at: now,
                asked: None,
                asks: 0,
            };
            self.messages.insert(self.next, message);
            self.next = self.next.wrapping_add(1);
        }
        Ok(())
    }

    /// What to ask for again: of each message that later shards have passed for longer than
    /// datagrams run out of order, the lost shards its parity does not cover, and one to spare,
    /// twice as many the second time, and then all that is missing. Asked again after a round trip
    /// and a half. Where nothing of a message came, or of a block of it, all of it is asked for.
    pub fn missing(&mut self, now: Instant) -> Vec<Missing> {
        let mut due = Vec::new();
        let newest = self.next.wrapping_sub(1);
        let (again, late) = (
            self.round_trip * 3 / 2 + Duration::from_millis(10),
            self.round_trip / 2 + Duration::from_millis(30),
        );
        for (&number, message) in &mut self.messages {
            let since = now.saturating_duration_since(message.at);
            let asked = message.asked.map(|at| now.saturating_duration_since(at));
            if since < REORDER || asked.is_some_and(|asked| asked < again) {
                continue;
            }
            let passed = number != newest || past(self.sent, number) > 0;
            let mut places = Vec::new();
            let blocks = message.blocks.len();
            for (i, block) in message.blocks.iter().enumerate() {
                let Some(block) = block.as_ref().filter(|block| !block.whole) else {
                    continue;
                };
                let all = block.data.len() + block.extra;
                // Shards behind the furthest that came may still be on their way in the newest.
                let sent = if passed || i + 1 < blocks {
                    all
                } else {
                    block.reached
                };
                let coming = all - sent;
                let covered = block.came + block.parity.len() + coming;
                let Some(short) = block.data.len().checked_sub(covered).filter(|n| *n > 0) else {
                    continue;
                };
                // Some to spare, parity shards among them: what took these may take the answer.
                let wanted = if message.asks > 1 {
                    sent
                } else {
                    short * (message.asks + 1) + 1
                };
                let came = |place: usize| match block.data.get(place) {
                    Some(shard) => shard.is_some(),
                    None => block
                        .parity
                        .iter()
                        .any(|(p, _)| p + block.data.len() == place),
                };
                let lost = (0..sent).filter(|place| !came(*place)).take(wanted);
                places.extend(lost.map(|place| [i as u8, place as u8]));
            }
            // Whole blocks of it, or its end, of which nothing came.
            let blank = passed && places.is_empty();
            // The newest message's end was lost: nothing came behind it to say so.
            if places.is_empty() && !blank && since < late {
                continue;
            }
            message.asks += 1;
            message.asked = Some(now);
            self.again += places.len() as u64;
            due.push(Missing { number, places });
        }
        due
    }
}

/// The message's bytes, once every block of it is whole.
fn finish(message: &Message) -> Option<Bytes> {
    let length = message.length?;
    let whole = |block: &Option<Block>| block.as_ref().is_some_and(|block| block.whole);
    if !message.blocks.iter().all(whole) {
        return None;
    }
    let mut shards = message
        .blocks
        .iter()
        .flatten()
        .flat_map(|b| b.data.iter().flatten());
    // Only a message's last shard is shorter than the rest.
    let size = shards.clone().map(Bytes::len).max()?;
    if shards.clone().count() * size < length {
        return None;
    }
    // A message in one shard is that shard's bytes, with no copy.
    if size >= length {
        return shards
            .next()
            .filter(|first| first.len() >= length)
            .map(|first| first.slice(..length));
    }
    let mut out = Vec::with_capacity(length);
    for shard in shards {
        let left = (length - out.len()).min(size);
        out.extend_from_slice(&shard[..left.min(shard.len())]);
        out.resize(out.len() + left.saturating_sub(shard.len()), 0);
    }
    Some(out.into())
}

/// Multiply every byte by `factor`, through the table of its multiples.
fn multiples(factor: u8) -> [u8; 256] {
    let mut powers = [0; 8];
    let mut power = factor;
    for slot in &mut powers {
        *slot = power;
        power = (power << 1) ^ (0x1D & (power >> 7).wrapping_neg());
    }
    let mut out = [0; 256];
    for (byte, to) in out.iter_mut().enumerate() {
        for (bit, power) in powers.iter().enumerate() {
            if byte >> bit & 1 == 1 {
                *to ^= power;
            }
        }
    }
    out
}

/// Add `factor` times `from` to `to`; `from` may be shorter, its rest zeros.
fn add(to: &mut [u8], from: &[u8], factor: u8) {
    if factor == 0 {
        return;
    }
    let by = multiples(factor);
    for (to, from) in to.iter_mut().zip(from) {
        *to ^= by[usize::from(*from)];
    }
}

/// Fill in a block's lost data shards from as many of its parity shards; whether they were enough.
fn rebuild(data: &mut [Option<Bytes>], parity: &[(usize, Bytes)]) -> bool {
    let lost: Vec<usize> = (0..data.len()).filter(|i| data[*i].is_none()).collect();
    if lost.is_empty() {
        return true;
    }
    if parity.len() < lost.len() {
        return false;
    }
    let sizes = data
        .iter()
        .flatten()
        .chain(parity.iter().map(|(_, shard)| shard));
    let size = sizes.map(Bytes::len).max().unwrap_or(0);
    // What the parity says of the lost shards alone, solved by elimination.
    let mut rows: Vec<(Vec<u8>, Vec<u8>)> = parity[..lost.len()]
        .iter()
        .map(|(number, shard)| {
            let mut sum = shard.to_vec();
            sum.resize(size, 0);
            for (place, shard) in data.iter().enumerate() {
                if let Some(shard) = shard {
                    add(&mut sum, shard, coefficient(*number, place));
                }
            }
            (
                lost.iter()
                    .map(|place| coefficient(*number, *place))
                    .collect(),
                sum,
            )
        })
        .collect();
    for i in 0..lost.len() {
        // Every square part of the matrix is invertible, so there is one.
        let Some(pivot) = (i..lost.len()).find(|row| rows[*row].0[i] != 0) else {
            return false;
        };
        rows.swap(i, pivot);
        let (of, sum) = &mut rows[i];
        let by = multiples(crate::repair::inverse(of[i]));
        for byte in of.iter_mut().chain(sum.iter_mut()) {
            *byte = by[usize::from(*byte)];
        }
        let (of, sum) = std::mem::take(&mut rows[i]);
        for (at, row) in rows.iter_mut().enumerate() {
            if at != i {
                let factor = row.0[i];
                add(&mut row.0, &of, factor);
                add(&mut row.1, &sum, factor);
            }
        }
        rows[i] = (of, sum);
    }
    for (place, (_, sum)) in lost.into_iter().zip(rows) {
        data[place] = Some(sum.into());
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repair::{Head, shards};

    const ROOM: usize = 1000;

    fn message(len: usize) -> Bytes {
        (0..len)
            .map(|i| (i * 31 % 251) as u8)
            .collect::<Vec<_>>()
            .into()
    }

    /// Message `number` of `len` bytes in shards, with the parity `loss` buys, on a path of 100 ms.
    fn sent(number: u32, len: usize, loss: f64) -> Vec<Bytes> {
        let head = Head {
            number,
            controls: 7,
            round_trip: Duration::from_millis(100),
        };
        shards(&[], head, &message(len), ROOM, loss, 0)
    }

    fn ms(ms: u64) -> Duration {
        Duration::from_millis(ms)
    }

    #[test]
    fn the_tables_of_blocks_of_which_little_came_count_as_held() {
        let now = Instant::now();
        let mut joiner = Joiner::default();
        let mut came = 0;
        let ended = (0..2 * MESSAGES_MAX).find_map(|number| {
            (0..=255).find_map(|block| {
                // One byte for each block, which is said to have as many places as one can.
                let mut shard = vec![OPCODE_SHARD];
                for word in [number, 0, MESSAGE_MAX as u32] {
                    shard.extend(word.to_be_bytes());
                }
                shard.extend([block, 0, BLOCK_MAX as u8, 0]);
                shard.resize(SHARD_HEADER + 1, 0);
                came += shard.len();
                joiner.push(&shard.into(), now).err()
            })
        });
        assert_eq!(ended, Some(JoinError::Full));
        assert!(came < HELD_MAX / 50, "after {came} bytes");
    }

    #[test]
    fn a_message_is_whole_in_any_order_and_once() {
        let now = Instant::now();
        for len in [1, 10, ROOM, 14_321, 400_000] {
            let mut joiner = Joiner::default();
            let mut all = sent(0, len, 0.1);
            all.reverse();
            all.extend(all.clone());
            let mut got = all
                .iter()
                .filter_map(|shard| joiner.push(shard, now).unwrap());
            let whole = got.next().expect("a whole message");
            assert_eq!((whole.number, whole.controls), (0, 7));
            assert_eq!(whole.data, message(len), "{len} bytes");
            assert_eq!(got.next(), None, "{len} bytes, a second time");
            assert!(!joiner.waits());
            assert_eq!(joiner.held, 0);
        }
    }

    #[test]
    fn what_the_parity_does_not_cover_is_asked_for_with_one_to_spare() {
        let start = Instant::now();
        let mut joiner = Joiner::default();
        let all = sent(0, 14_000, 0.0);
        assert_eq!(all.len(), 14);
        for (i, shard) in all.iter().enumerate() {
            if ![3, 9].contains(&i) {
                assert_eq!(joiner.push(shard, start).unwrap(), None);
            }
        }
        assert_eq!(joiner.missing(start + ms(3)), [], "they may be late");
        let first = joiner.missing(start + ms(5));
        assert_eq!(
            first,
            [Missing {
                number: 0,
                places: vec![[0, 3], [0, 9]]
            }]
        );
        assert_eq!(
            joiner.missing(start + ms(100)),
            [],
            "the answer is on its way"
        );
        assert_eq!(joiner.missing(start + ms(166)).len(), 1, "and was lost");
        joiner.push(&all[9], start + ms(300)).unwrap();
        let whole = joiner.push(&all[3], start + ms(300)).unwrap().unwrap();
        assert_eq!(whole.data, message(14_000));
        assert_eq!(joiner.missing(start + ms(900)), []);
    }

    #[test]
    fn a_message_lost_whole_is_missed_once_something_says_it_was_sent() {
        let start = Instant::now();
        let mut joiner = Joiner::default();
        for shard in sent(1, 500, 0.0) {
            assert!(joiner.push(&shard, start).unwrap().is_some());
        }
        let all = |number| Missing {
            number,
            places: Vec::new(),
        };
        assert_eq!(
            joiner.missing(start + ms(5)),
            [all(0)],
            "a later one passed it"
        );
        joiner.done(0, start).unwrap();
        joiner.sent(3, start).unwrap();
        assert_eq!(
            joiner.missing(start + ms(5)),
            [all(2)],
            "the lane went quiet"
        );
    }

    #[test]
    fn the_lost_end_of_the_newest_message_is_asked_for_after_a_while() {
        let start = Instant::now();
        let mut joiner = Joiner::default();
        let all = sent(0, 5_000, 0.0);
        all[..4]
            .iter()
            .for_each(|shard| assert!(joiner.push(shard, start).unwrap().is_none()));
        assert_eq!(joiner.missing(start + ms(60)), []);
        let due = joiner.missing(start + ms(90));
        assert_eq!(due.len(), 1, "nothing says so but the time");
    }

    #[test]
    fn numbers_wrap() {
        let now = Instant::now();
        let mut joiner = Joiner {
            next: u32::MAX,
            sent: u32::MAX,
            ..Joiner::default()
        };
        for number in [u32::MAX, 0, 1] {
            let whole = joiner
                .push(&sent(number, 10, 0.0)[0], now)
                .unwrap()
                .unwrap();
            assert_eq!(whole.number, number);
        }
        joiner.sent(3, now).unwrap();
        assert_eq!(joiner.missing(now + ms(5)).len(), 1);
    }

    /// Nothing a peer writes in a header makes this end hold more than what came.
    #[test]
    fn what_a_peer_announces_is_not_believed() {
        let now = Instant::now();
        let mut joiner = Joiner::default();
        let far = &sent(MESSAGES_MAX, 10, 0.0)[0];
        assert_eq!(joiner.push(far, now), Err(JoinError::Behind));
        let good = sent(0, 5_000, 0.0)[0].to_vec();
        for (at, bytes) in [
            (9, &[0xff; 4][..]),
            (14, &[200]),
            (15, &[0]),
            (15, &[255]),
            (16, &[255]),
            (0, &[1]),
        ] {
            let mut bad = good.clone();
            bad[at..at + bytes.len()].copy_from_slice(bytes);
            assert_eq!(
                Joiner::default().push(&bad.into(), now),
                Ok(None),
                "byte {at}"
            );
        }
        for len in 0..=SHARD_HEADER {
            let short = Bytes::from(good.clone()).slice(..len);
            assert_eq!(Joiner::default().push(&short, now), Ok(None));
        }
    }

    /// A shard past the end its block's first one gave it would be further than there is to ask for.
    #[test]
    fn shards_that_disagree_about_their_block_are_let_go() {
        let now = Instant::now();
        let mut joiner = Joiner::default();
        let all = sent(0, 5_000, 0.0);
        assert_eq!(joiner.push(&all[0], now), Ok(None));
        let mut bad = all[1].to_vec();
        (bad[14], bad[16]) = (70, 80);
        assert_eq!(joiner.push(&bad.into(), now), Ok(None));
        assert_eq!(
            joiner.missing(now + ms(5)),
            [],
            "one shard came, and no more is known"
        );
    }

    #[test]
    fn the_shards_held_are_bounded() {
        let now = Instant::now();
        let mut joiner = Joiner::default();
        let mut one = sent(0, 159 * ROOM, 0.0)[0].to_vec();
        one.resize(SHARD_HEADER + 60_000, 0);
        let mut ended = Ok(None);
        for i in 0..2_000u32 {
            one[1..5].copy_from_slice(&(i / 100).to_be_bytes());
            one[14] = (i % 100) as u8;
            ended = joiner.push(&one.clone().into(), now);
            if ended.is_err() {
                break;
            }
        }
        assert_eq!(ended, Err(JoinError::Full));
        assert!(
            joiner.held <= HELD_MAX + 70_000,
            "a shard and its table over"
        );
    }
}
