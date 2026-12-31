/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Video in datagrams, and the parity that replaces the ones a path loses.
//!
//! A bulk message is cut into blocks of up to [`BLOCK_MAX`] shards of one size, the last padded
//! with zeros, and each block gets parity shards of a systematic Reed-Solomon code over GF(2^8):
//! the data shards go as they are, and any as many shards of a block as it has data rebuild it.
//! The code's matrix is a Cauchy matrix, every square part of which is invertible, so it does not
//! matter which shards are lost.
//!
//! That edge is hard. A block with `m` parity shards survives the loss of `m` of its shards, and
//! none more: at `m` a quarter of the data, one shard in five. [`parity`] buys for the loss the
//! path showed of late, as if each packet were lost on its own. A path that loses several in a
//! row goes past that, and what falls past it the page asks for again; [`Spare`] is what the
//! blocks to come carry on top for it.
//!
//! The arithmetic is exclusive-or for addition and multiplication modulo x^8+x^4+x^3+x^2+1
//! (0x11D). [`crate::join`] rebuilds, and the page's `lib/webtransport-repair.ts`.

use std::time::{Duration, Instant};

use bytes::{BufMut, Bytes, BytesMut};

/// The most data shards of one block, which with its parity stays under GF(2^8)'s 256.
pub const BLOCK_MAX: usize = 160;
/// The most parity shards of one block.
pub const PARITY_MAX: usize = 80;
/// Bytes ahead of a shard: [`OPCODE_SHARD`], the message's number and the control messages sent
/// before it (`u32`), its length (`u32`), the block, and in the block the shard's place, the data
/// shards, and the parity shards; then the path's round trip in milliseconds (`u16`), by which
/// the page times what it asks for again.
pub const SHARD_HEADER: usize = 19;
/// Where a shard's block and its place are in the header.
pub const PLACE_AT: usize = 13;
/// The first byte of a datagram that carries a shard rather than a message.
pub const OPCODE_SHARD: u8 = 0x0A;

/// Powers and logarithms of GF(2^8).
struct Field {
    exp: [u8; 512],
    log: [u8; 256],
}

const FIELD: Field = {
    let mut exp = [0; 512];
    let mut log = [0; 256];
    let mut x: u16 = 1;
    let mut i = 0;
    while i < 255 {
        exp[i] = x as u8;
        exp[i + 255] = x as u8;
        log[x as usize] = i as u8;
        x <<= 1;
        if x & 0x100 != 0 {
            x ^= 0x11D;
        }
        i += 1;
    }
    Field { exp, log }
};

pub(crate) fn inverse(a: u8) -> u8 {
    FIELD.exp[255 - usize::from(FIELD.log[usize::from(a)])]
}

/// What data shard `data` counts toward parity shard `parity`: 1 / (x + y), x and y apart.
pub(crate) fn coefficient(parity: usize, data: usize) -> u8 {
    let x = (BLOCK_MAX + parity) as u8;
    inverse(x ^ data as u8)
}

/// A shard times each power of two, one after the other: every multiple of it is a sum of these,
/// so what one shard adds to all the parity of its block costs one pass over it for each power
/// and exclusive-ors.
fn doublings(shard: &[u8], out: &mut [u8]) {
    let size = out.len() / 8;
    out[..size].fill(0);
    out[..shard.len()].copy_from_slice(shard);
    for bit in 1..8 {
        let (done, rest) = out.split_at_mut(bit * size);
        for (to, from) in rest[..size].iter_mut().zip(&done[(bit - 1) * size..]) {
            *to = (from << 1) ^ (0x1D & (from >> 7).wrapping_neg());
        }
    }
}

/// How a message of `len` bytes is cut for datagrams that carry `room` bytes of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cut {
    /// The bytes of a shard.
    pub shard: usize,
    /// The blocks, and the data shards of all of them together.
    pub blocks: usize,
    pub shards: usize,
}

impl Cut {
    pub fn new(len: usize, room: usize) -> Cut {
        let shards = len.div_ceil(room).max(1);
        Cut {
            shard: len.div_ceil(shards).max(1),
            blocks: shards.div_ceil(BLOCK_MAX),
            shards,
        }
    }

    /// The data shards of block `block`, by their place in the message: the blocks differ by one
    /// at most.
    pub fn block(&self, block: usize) -> std::ops::Range<usize> {
        let at = |block: usize| block * self.shards / self.blocks;
        at(block)..at(block + 1)
    }
}

/// The loss from which on a block's parity is bought by the chance that it does not suffice, and
/// that chance: one frame in five hundred is asked for again, one in eight seconds at 60 a second.
/// Under it three standard deviations over the mean come to about the same.
const HEAVY: f64 = 0.08;
const FALLS_SHORT: f64 = 0.002;
/// The most loss parity is bought for.
const LOSS_MOST: f64 = 0.3;

/// The parity shards of a block of `data` against losing `loss` of what is sent: enough that three
/// standard deviations over the mean are covered, and at least one where any loss was told of. On
/// a path that loses much, as many as leave [`FALLS_SHORT`] of the blocks to be asked for: a small
/// block takes more than its data for that.
pub fn parity(data: usize, loss: f64) -> usize {
    if loss <= 0.0 {
        return 0;
    }
    let loss = loss.min(LOSS_MOST);
    let sent = data as f64 / (1.0 - loss);
    let need = sent * loss + 3.0 * (sent * loss * (1.0 - loss)).sqrt();
    let need = (need.ceil() as usize).clamp(1, PARITY_MAX.min(data.max(2)));
    if loss < HEAVY {
        return need;
    }
    (need..PARITY_MAX)
        .find(|extra| falls_short(data, *extra, loss) <= FALLS_SHORT)
        .unwrap_or(PARITY_MAX)
}

/// The chance that fewer than `data` of `data + extra` shards come where each is lost with chance
/// `loss`.
fn falls_short(data: usize, extra: usize, loss: f64) -> f64 {
    let odds = (1.0 - loss) / loss;
    // From all of them lost to one short of enough.
    let mut one = loss.powi((data + extra) as i32);
    let mut sum = 0.0;
    for came in 0..data {
        sum += one;
        one *= odds * (data + extra - came) as f64 / (came + 1) as f64;
    }
    sum
}

/// `extra` parity shards of a block of `data` and `spare` more, the spare never taking them past
/// half the data.
fn with_spare(data: usize, extra: usize, spare: usize) -> usize {
    extra.max((extra + spare).min(data / 2)).min(PARITY_MAX)
}

/// The parity shards added for a path that loses several in a row: as many as the page last had to
/// ask for, fading with [`SPARE_FADES`].
#[derive(Debug)]
pub struct Spare {
    shards: f64,
    at: Instant,
}

/// How long until a third is left of what one request adds.
const SPARE_FADES: Duration = Duration::from_secs(5);

impl Spare {
    pub fn new(now: Instant) -> Spare {
        Spare {
            shards: 0.0,
            at: now,
        }
    }

    fn left(&self, now: Instant) -> f64 {
        let since = now.saturating_duration_since(self.at);
        self.shards * (-since.as_secs_f64() / SPARE_FADES.as_secs_f64()).exp()
    }

    /// A page asked for `shards` of a message, one of them to spare.
    pub fn asked(&mut self, shards: usize, now: Instant) {
        self.shards = self.left(now).max(shards.saturating_sub(1) as f64);
        self.at = now;
    }

    /// The parity shards to add to a block now.
    pub fn shards(&self, now: Instant) -> usize {
        self.left(now).round() as usize
    }
}

/// What every shard of a message says of it.
#[derive(Clone, Copy, Debug, Default)]
pub struct Head {
    pub number: u32,
    pub controls: u32,
    pub round_trip: Duration,
}

/// A bulk message as datagrams: its data shards, then its parity shards, block by block.
pub fn shards(
    prefix: &[u8],
    said: Head,
    data: &Bytes,
    room: usize,
    loss: f64,
    spare: usize,
) -> Vec<Bytes> {
    let cut = Cut::new(data.len(), room);
    let mut out = Vec::new();
    let mut powers = vec![0; 8 * cut.shard];
    let part = |i: usize| {
        let from = (i * cut.shard).min(data.len());
        &data[from..(from + cut.shard).min(data.len())]
    };
    for block in 0..cut.blocks {
        let range = cut.block(block);
        let have = range.len();
        let extra = with_spare(have, parity(have, loss), spare);
        let head = |place: usize| {
            let mut one = BytesMut::with_capacity(prefix.len() + SHARD_HEADER + cut.shard);
            one.put_slice(prefix);
            one.put_u8(OPCODE_SHARD);
            one.put_u32(said.number);
            one.put_u32(said.controls);
            one.put_u32(data.len() as u32);
            one.put_u8(block as u8);
            one.put_u8(place as u8);
            one.put_u8(have as u8);
            one.put_u8(extra as u8);
            one.put_u16(u16::try_from(said.round_trip.as_millis()).unwrap_or(u16::MAX));
            one
        };
        for (place, i) in range.clone().enumerate() {
            let mut one = head(place);
            one.put_slice(part(i));
            out.push(one.freeze());
        }
        let start = prefix.len() + SHARD_HEADER;
        let mut parity: Vec<BytesMut> = (0..extra).map(|p| head(have + p)).collect();
        for one in &mut parity {
            one.resize(start + cut.shard, 0);
        }
        for (place, i) in range.enumerate().filter(|_| extra > 0) {
            doublings(part(i), &mut powers);
            for (p, one) in parity.iter_mut().enumerate() {
                let factor = coefficient(p, place);
                let ones = powers.chunks_exact(cut.shard).enumerate();
                for (_, power) in ones.filter(|(bit, _)| factor >> bit & 1 == 1) {
                    for (to, from) in one[start..].iter_mut().zip(power) {
                        *to ^= from;
                    }
                }
            }
        }
        out.extend(parity.into_iter().map(BytesMut::freeze));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the reader makes of the shards that came.
    fn rebuild(shards: &[Bytes]) -> Option<Bytes> {
        let mut joiner = crate::join::Joiner::default();
        let now = Instant::now();
        let mut came = shards.iter().map(|shard| joiner.push(shard, now).unwrap());
        came.find_map(|whole| whole).map(|whole| whole.data)
    }

    fn message(len: usize) -> Bytes {
        (0..len)
            .map(|i| (i * 31 % 251) as u8)
            .collect::<Vec<_>>()
            .into()
    }

    #[test]
    fn a_message_is_its_data_shards_where_none_is_lost() {
        for len in [1, 999, 1000, 1001, 14_000, 400_000] {
            let data = message(len);
            let sent = shards(&[], Head::default(), &data, 1000, 0.0, 0);
            assert_eq!(sent.len(), len.div_ceil(1000));
            assert!(sent.iter().all(|s| s.len() <= 1000 + SHARD_HEADER));
            assert_eq!(rebuild(&sent).unwrap(), data);
        }
    }

    /// The published edge: a block of `k` and `m` is rebuilt from any `k`, never from fewer.
    #[test]
    fn any_as_many_shards_as_the_data_rebuild_it_and_no_fewer() {
        for (len, loss) in [
            (14_000, 0.05),
            (14_000, 0.2),
            (60_000, 0.1),
            (3_000, 0.03),
            (2_000, 0.25),
            (160_000, 0.3),
        ] {
            let data = message(len);
            let sent = shards(&[], Head::default(), &data, 1000, loss, 0);
            let have = len.div_ceil(1000);
            let extra = sent.len() - have;
            assert_eq!(extra, parity(have, loss));
            for seed in 0..200usize {
                // A different set of `lost` shards each time.
                let without = |lost: usize| {
                    let mut left: Vec<_> = sent.clone();
                    for i in 0..lost {
                        left.remove((seed * 7919 + i * 104_729) % left.len());
                    }
                    left
                };
                assert_eq!(rebuild(&without(extra)).unwrap(), data, "{extra} lost");
                assert_eq!(rebuild(&without(extra + 1)), None, "one more");
            }
        }
    }

    #[test]
    fn blocks_stay_within_the_field() {
        let cut = Cut::new(2_000_000, 1000);
        assert_eq!(
            (0..cut.blocks).map(|b| cut.block(b).len()).sum::<usize>(),
            2000
        );
        for block in 0..cut.blocks {
            let data = cut.block(block).len();
            assert!(data <= BLOCK_MAX && data + parity(data, 1.0) <= 255);
        }
    }

    #[test]
    fn parity_grows_with_the_loss_told_of() {
        assert_eq!(parity(14, 0.0), 0);
        let few: Vec<_> = [0.01, 0.03, 0.1, 0.2].map(|l| parity(14, l)).into();
        assert_eq!(few, [2, 3, 7, 11]);
        assert!(parity(1, 0.01) == 1);
    }

    /// However few shards a frame has and however much the path loses, about one frame in five
    /// hundred waits for a round trip more, and the parity never goes down as the loss goes up.
    #[test]
    fn heavy_loss_leaves_few_frames_to_ask_for() {
        for have in [1, 2, 4, 8, 14, 30, 80] {
            let mut before = 0;
            for loss in [0.05, 0.07, 0.08, 0.1, 0.15, 0.2, 0.25, 0.3] {
                let extra = parity(have, loss);
                assert!(extra >= before, "{have} at {loss}: {extra} after {before}");
                before = extra;
                if loss >= HEAVY {
                    let covered = whole(have, extra, loss, 50_000);
                    assert!(covered > 0.997, "{have}+{extra} at {loss}: {covered}");
                    let least = whole(have, extra - 1, loss, 50_000);
                    assert!(least < 0.9995, "{have}+{extra} at {loss}: no fewer do");
                }
            }
        }
    }

    #[test]
    fn what_a_page_asks_for_is_added_for_a_while() {
        let now = Instant::now();
        let mut spare = Spare::new(now);
        assert_eq!(spare.shards(now), 0);
        spare.asked(5, now);
        spare.asked(2, now);
        assert_eq!(
            spare.shards(now),
            4,
            "the most of late, without the one to spare"
        );
        assert_eq!(spare.shards(now + SPARE_FADES), 1);
        assert_eq!(spare.shards(now + 4 * SPARE_FADES), 0);
        assert_eq!(with_spare(14, 2, 3), 5);
        assert_eq!(with_spare(14, 2, 30), 7, "half the data at most");
        assert_eq!(
            with_spare(14, 9, 3),
            9,
            "which takes nothing from the loss's own"
        );
        assert_eq!(with_spare(1, 1, 5), 1);
        assert_eq!(with_spare(160, 80, 5), PARITY_MAX);
    }

    /// The same bytes as the page's audit (`tests/tools/webtransport_repair_audit.ts`) holds its
    /// own arithmetic to.
    #[test]
    fn the_parity_is_the_pages() {
        let sent = shards(&[], Head::default(), &message(10), 4, 0.07, 0);
        assert_eq!(sent.len(), 5);
        let hex = |s: &Bytes| -> String {
            s[SHARD_HEADER..]
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect()
        };
        assert_eq!([hex(&sent[3]), hex(&sent[4])], ["ab9fe425", "ba070ecf"]);
    }

    /// The share of blocks of `have` and `extra` shards that come whole where each shard is lost
    /// with chance `loss`, over `blocks` of them.
    fn whole(have: usize, extra: usize, loss: f64, blocks: u32) -> f64 {
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        let mut draw = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 11) as f64 / (1u64 << 53) as f64
        };
        let came = |draw: &mut dyn FnMut() -> f64| {
            (0..have + extra).filter(|_| draw() >= loss).count() >= have
        };
        f64::from((0..blocks).map(|_| u32::from(came(&mut draw))).sum::<u32>()) / f64::from(blocks)
    }

    /// What the parity bought for a loss covers of it, the round trips saved. The edge is hard,
    /// so it is held from both sides: a block bought for a loss mostly survives it, and one
    /// bought for less than half of what it meets mostly does not.
    #[test]
    fn the_loss_each_parity_covers() {
        // 14 shards are a frame at 8 Mbit/s and 60 a second, 80 a key frame.
        for have in [4, 14, 80] {
            for loss in [0.01, 0.03, 0.05, 0.1, 0.2] {
                let extra = parity(have, loss);
                let covered = whole(have, extra, loss, 20_000);
                assert!(covered > 0.98, "{have}+{extra} at {loss}: {covered}");
                // Two more than that for a frame of a few shards, whose chance is coarse.
                let most = have as f64 * (3.0 * loss + 0.5) + 2.0;
                assert!((extra as f64) < most, "{have}+{extra} at {loss}");
            }
        }
        // A quarter of parity: nearly all at a tenth lost, half at a fifth, none at two fifths.
        for (loss, least, most) in [(0.10, 0.98, 1.0), (0.20, 0.35, 0.65), (0.40, 0.0, 0.01)] {
            let covered = whole(80, 20, loss, 20_000);
            assert!(
                (least..=most).contains(&covered),
                "80+20 at {loss}: {covered}"
            );
        }
    }
}
