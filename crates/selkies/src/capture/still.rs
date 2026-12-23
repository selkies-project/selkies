/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! A page's side of the still screen's tiles (`pixelflux::still`): the tiles waiting for its path
//! (`StillTiles`) and how much of them the path holds at once (`StillWindow`). One writer per page
//! and transport takes them in turn.
//!
//! A tile is up to 80 kB, a quarter of a second of a 3 Mbit/s path, and a refresh of a whole
//! screen a megabyte, so what a page joins back together (`_stillparts,1`) goes as parts, few
//! enough on the path that a frame behind them waits `QUEUE_S` for them at most. A tile whose
//! every block changed before it went is dropped, the rest of one on its way as well. A page that
//! joins none takes whole tiles, each once it took the one before.

use std::collections::{HashSet, VecDeque};
use std::time::Duration;

use bytes::Bytes;
use pixelflux::sink::StillUpdate;

/// The opcode of a still message (`ws::protocol::OPCODE_STILL`).
const OPCODE: u8 = 0x08;
/// The kind of a part of a tile's message: a flag byte (`FIRST`, `LAST`), then the part. A first
/// part drops what the page held of a message before it.
const KIND_PART: u8 = 4;
/// The kind of the end of a refresh whose last tile was dropped, then its `u32` stamp: the page
/// shows the tiles it got.
const KIND_END: u8 = 5;
const FIRST: u8 = 1;
const LAST: u8 = 2;

/// Side of the blocks tiles and clears are counted in (`pixelflux::still`).
const BLOCK: usize = 16;

/// What the parts on a path may make a message behind them wait, in seconds.
const QUEUE_S: f64 = 0.015;
/// The least one part carries, and the share of the window it is: small, since the time a part
/// takes to go onto a path reads as a queue.
const PART_MIN: usize = 1200;
const PARTS: usize = 10;
/// The most parts out at once, however small: a socket keeps 25 pings outstanding, the video's
/// among them (`ws::uplink::PENDING_MAX`).
const OUT_MAX: usize = 12;
/// The window's bounds, and where it starts, in bytes.
const WINDOW_MIN: f64 = 4.0 * PART_MIN as f64;
const WINDOW_MAX: f64 = (1 << 20) as f64;
const WINDOW_START: f64 = 8.0 * 1024.0;
/// After this long with nothing sent the path is learned again.
const IDLE_S: f64 = 2.0;
/// The window grows on the least of this many round trips, and shrinks on the least of
/// `STANDING_S` of them: a queue stands that long, jitter does not.
const RECENT: usize = 4;
const STANDING_S: f64 = 0.15;
/// How long a least round trip stands for the path, once and at most twice: a path that grew
/// longer reads as a queue until then.
const FLOOR_S: f64 = 10.0;

/// A tile, or the end of a refresh, waiting for its page's path.
struct Queued {
    message: Bytes,
    stamp: u32,
    /// It ends its refresh.
    ends: bool,
    /// The tile's place in blocks, and which of them hold what the screen still shows.
    at: [usize; 4],
    fresh: Vec<bool>,
    /// The bytes of it that went.
    sent: usize,
}

#[derive(Default)]
struct Queue {
    tiles: VecDeque<Queued>,
    /// The page joins parts.
    parts: bool,
    /// The refresh a tile of which went whole, until its end did.
    open: Option<u32>,
    /// The blocks the page holds, or will once what is queued went.
    held: HashSet<[usize; 2]>,
    /// The page missed no update since its last reset, so it shows nothing `held` leaves out.
    follows: bool,
    /// The refresh a tile of which was queued, until its end was.
    begun: Option<u32>,
    /// The display the page follows (`follow`).
    display: String,
}

/// The blocks a rectangle reaches.
fn blocks(rect: [u16; 4]) -> impl Iterator<Item = [usize; 2]> + use<> {
    let [x, y, w, h] = rect.map(usize::from);
    let columns = x / BLOCK..(x + w).div_ceil(BLOCK);
    (y / BLOCK..(y + h).div_ceil(BLOCK)).flat_map(move |by| columns.clone().map(move |bx| [bx, by]))
}

/// A page's still tiles waiting for room on its path, and what it holds of the still screen.
#[derive(Default)]
pub struct StillTiles {
    queue: parking_lot::Mutex<Queue>,
    wake: tokio::sync::Notify,
}

impl StillTiles {
    /// The page joins parts of a tile's message (`_stillparts,1`).
    pub fn set_parts(&self) {
        self.queue.lock().parts = true;
    }

    pub fn parts(&self) -> bool {
        self.queue.lock().parts
    }

    /// One update, as `message`: a tile is queued unless the page holds all of it, and the rest
    /// go at once where this returns true. A reset drops the tiles queued, and so does a restart
    /// for a page that missed an update, to which it is a reset; one that follows the screen
    /// keeps what it holds, all of it still shown.
    pub fn take(&self, update: &StillUpdate, message: &Bytes) -> bool {
        match update {
            StillUpdate::Tile {
                stamp, rect, more, ..
            } => {
                let mut queue = self.queue.lock();
                let fresh = blocks(*rect).fold(false, |fresh, b| queue.held.insert(b) | fresh);
                // The page shows a refresh once the tile that ends it came.
                let ends = !more && queue.begun == Some(*stamp);
                if fresh || ends {
                    queue.begun = more.then_some(*stamp);
                    drop(queue);
                    self.push(message.clone(), *stamp, *rect, *more);
                }
                false
            }
            StillUpdate::Clear { stamp, rects, .. } => {
                let mut queue = self.queue.lock();
                for b in rects.iter().copied().flat_map(blocks) {
                    queue.held.remove(&b);
                }
                drop(queue);
                self.clear(*stamp, rects);
                true
            }
            StillUpdate::Restart { .. } if self.queue.lock().follows => false,
            StillUpdate::Reset { .. } | StillUpdate::Restart { .. } => {
                self.reset();
                true
            }
        }
    }

    /// The page missed an update: the next restart resets it.
    pub fn miss(&self) {
        let mut queue = self.queue.lock();
        queue.follows = false;
        queue.held.clear();
    }

    /// The updates that follow are `display`'s: a page that followed another missed some.
    pub fn follow(&self, display: &str) {
        if self.queue.lock().display != display {
            self.miss();
            display.clone_into(&mut self.queue.lock().display);
        }
    }

    /// Queue a tile's `message`, the pixels of `rect` at frame `stamp`; `more` of its refresh
    /// follow.
    fn push(&self, message: Bytes, stamp: u32, rect: [u16; 4], more: bool) {
        let [x, y, w, h] = rect.map(usize::from);
        let (x0, y0) = (x / BLOCK, y / BLOCK);
        let (x1, y1) = ((x + w).div_ceil(BLOCK), (y + h).div_ceil(BLOCK));
        self.queue.lock().tiles.push_back(Queued {
            message,
            stamp,
            ends: !more,
            at: [x0, y0, x1, y1],
            fresh: vec![true; (x1 - x0) * (y1 - y0)],
            sent: 0,
        });
        self.wake.notify_one();
    }

    /// Drop every tile queued: a reset made them stale.
    fn reset(&self) {
        let mut queue = self.queue.lock();
        queue.tiles.clear();
        queue.open = None;
        queue.begun = None;
        queue.held.clear();
        queue.follows = true;
    }

    /// Frame `stamp` changed `rects`: drop the tiles nothing of which shows any more, for a page
    /// that joins parts. A refresh that loses its last tile so is ended behind what is left of it.
    fn clear(&self, stamp: u32, rects: &[[u16; 4]]) {
        let mut queue = self.queue.lock();
        if !queue.parts {
            return;
        }
        let mut ends = Vec::new();
        queue.tiles.retain_mut(|tile| {
            // Stamps count up and wrap.
            if tile.fresh.is_empty() || (stamp.wrapping_sub(tile.stamp) as i32) <= 0 {
                return true;
            }
            let [x0, y0, x1, y1] = tile.at;
            for [x, y, w, h] in rects.iter().map(|r| r.map(usize::from)) {
                for by in (y / BLOCK).max(y0)..(y + h).div_ceil(BLOCK).min(y1) {
                    for bx in (x / BLOCK).max(x0)..(x + w).div_ceil(BLOCK).min(x1) {
                        tile.fresh[(by - y0) * (x1 - x0) + bx - x0] = false;
                    }
                }
            }
            let keep = tile.fresh.contains(&true);
            if !keep && tile.ends {
                ends.push(tile.stamp);
            }
            keep
        });
        for stamp in ends {
            let last = queue.tiles.iter().rposition(|t| t.stamp == stamp);
            if last.is_none() && queue.open != Some(stamp) {
                continue;
            }
            let mut message = vec![OPCODE, KIND_END];
            message.extend_from_slice(&stamp.to_be_bytes());
            queue.tiles.insert(
                last.map_or(0, |i| i + 1),
                Queued {
                    message: message.into(),
                    stamp,
                    ends: true,
                    at: [0; 4],
                    fresh: Vec::new(),
                    sent: 0,
                },
            );
        }
    }

    /// Wait for a tile; false once `open` says the page's path closed.
    pub async fn ready(&self, open: impl Fn() -> bool) -> bool {
        loop {
            if !self.queue.lock().tiles.is_empty() {
                return true;
            }
            if !open() {
                return false;
            }
            let _ = tokio::time::timeout(Duration::from_secs(1), self.wake.notified()).await;
        }
    }

    /// The next tile's message whole, for a page that joins no parts.
    pub fn tile(&self) -> Option<Bytes> {
        self.queue.lock().tiles.pop_front().map(|t| t.message)
    }

    /// The next message for a page that joins parts, with about `size` bytes of a tile.
    pub fn part(&self, size: usize) -> Option<Bytes> {
        let mut queue = self.queue.lock();
        let tile = queue.tiles.front_mut()?;
        if tile.fresh.is_empty() {
            queue.open = None;
            return queue.tiles.pop_front().map(|t| t.message);
        }
        let end = (tile.sent + size.max(1)).min(tile.message.len());
        let last = end == tile.message.len();
        let mut part = Vec::with_capacity(end - tile.sent + 3);
        let first = if tile.sent == 0 { FIRST } else { 0 };
        part.extend_from_slice(&[OPCODE, KIND_PART, first | if last { LAST } else { 0 }]);
        part.extend_from_slice(&tile.message[tile.sent..end]);
        tile.sent = end;
        if last {
            let open = (!tile.ends).then_some(tile.stamp);
            queue.tiles.pop_front();
            queue.open = open;
        }
        Some(part.into())
    }
}

/// How many bytes of still tiles a path holds at once, so that they queue on it for `QUEUE_S` at
/// the most: it grows while the parts' round trips stay near the path's least, doubling a round
/// trip until they first do not, and shrinks once anything, the tiles or the video beside them,
/// makes the path's queue stand longer.
pub struct StillWindow {
    bytes: f64,
    /// The bytes and the parts not yet answered.
    out: usize,
    parts: usize,
    climbing: bool,
    /// When the last parts were answered, and their round trips.
    recent: VecDeque<(f64, f64)>,
    /// The least round trips of this stretch of `FLOOR_S` and of the one before, and since when.
    floors: [f64; 2],
    floor_at: f64,
    sent_at: f64,
}

impl Default for StillWindow {
    fn default() -> Self {
        Self {
            bytes: WINDOW_START,
            out: 0,
            parts: 0,
            climbing: true,
            recent: VecDeque::new(),
            floors: [f64::INFINITY; 2],
            floor_at: 0.0,
            sent_at: 0.0,
        }
    }
}

impl StillWindow {
    /// The bytes the next part should carry.
    pub fn part(&self) -> usize {
        (self.bytes as usize / PARTS).max(PART_MIN)
    }

    /// Whether the path takes another part now.
    pub fn room(&self) -> bool {
        self.parts == 0 || self.parts < OUT_MAX && (self.out + self.part()) as f64 <= self.bytes
    }

    /// A part of `len` bytes goes out at `now`, in seconds.
    pub fn sent(&mut self, len: usize, now: f64) {
        if self.parts == 0 && now - self.sent_at > IDLE_S {
            self.bytes = self.bytes.min(WINDOW_START);
            self.climbing = true;
            self.recent.clear();
        }
        self.sent_at = now;
        self.out += len;
        self.parts += 1;
    }

    /// Nothing sent was heard of for too long: what is out is taken for lost.
    pub fn lost(&mut self) {
        self.out = 0;
        self.parts = 0;
    }

    /// A part of `len` bytes was answered at `now`, `rtt` seconds after it went.
    pub fn answered(&mut self, len: usize, rtt: f64, now: f64) {
        self.out = self.out.saturating_sub(len);
        self.parts = self.parts.saturating_sub(1);
        if now - self.floor_at > FLOOR_S {
            self.floors = [f64::INFINITY, self.floors[0]];
            self.floor_at = now;
        }
        self.floors[0] = self.floors[0].min(rtt);
        let floor = self.floors[0].min(self.floors[1]);
        self.recent.push_front((now, rtt));
        while self.recent.len() > RECENT
            && self
                .recent
                .back()
                .is_some_and(|(at, _)| now - at > STANDING_S)
        {
            self.recent.pop_back();
        }
        let queue = |last: usize| {
            let least = self.recent.iter().take(last).map(|(_, rtt)| *rtt);
            (least.fold(f64::INFINITY, f64::min) - floor) / QUEUE_S
        };
        let (newest, standing) = (queue(RECENT), queue(usize::MAX));
        let len = len as f64;
        if newest > 1.0 {
            self.climbing = false;
            self.bytes -= len * (standing - 1.0).clamp(0.0, 1.0) / 2.0;
        } else if self.climbing {
            self.bytes += len;
        } else {
            self.bytes += len * (1.0 - newest) / 4.0;
        }
        self.bytes = self.bytes.clamp(WINDOW_MIN, WINDOW_MAX);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A tile's message: its header, then `fill` up to `len` bytes.
    fn message(fill: u8, len: usize) -> Bytes {
        vec![fill; len].into()
    }

    /// What a page joining parts makes of `sent`: the messages whole, and the refreshes ended.
    fn joined(sent: &[Bytes]) -> (Vec<Bytes>, Vec<u32>) {
        let (mut whole, mut ends, mut held) = (Vec::new(), Vec::new(), Vec::new());
        for m in sent {
            if m[1] == KIND_END {
                ends.push(u32::from_be_bytes(m[2..6].try_into().unwrap()));
                continue;
            }
            assert_eq!(m[..2], [OPCODE, KIND_PART]);
            if m[2] & FIRST != 0 {
                held.clear();
            }
            held.extend_from_slice(&m[3..]);
            if m[2] & LAST != 0 {
                whole.push(Bytes::from(std::mem::take(&mut held)));
            }
        }
        (whole, ends)
    }

    fn rest(tiles: &StillTiles, size: usize) -> Vec<Bytes> {
        std::iter::from_fn(|| tiles.part(size)).collect()
    }

    #[test]
    fn a_tile_goes_in_parts_that_join_into_its_message() {
        let tiles = StillTiles::default();
        tiles.set_parts();
        tiles.push(message(1, 2500), 5, [0, 0, 64, 16], true);
        tiles.push(message(2, 900), 5, [0, 16, 64, 16], false);
        let sent = rest(&tiles, 1000);
        assert_eq!(
            sent.iter().map(|m| (m.len(), m[2])).collect::<Vec<_>>(),
            [(1003, FIRST), (1003, 0), (503, LAST), (903, FIRST | LAST)]
        );
        assert_eq!(
            joined(&sent).0,
            [message(1, 2500), message(2, 900)],
            "each whole, in order"
        );
    }

    /// What the updates send at once, by kind, and how many tiles they leave queued.
    fn taken(tiles: &StillTiles, updates: &[StillUpdate]) -> (Vec<u8>, usize) {
        let before = tiles.queue.lock().tiles.len();
        let sent = updates
            .iter()
            .filter_map(|u| {
                let message = crate::ws::protocol::still_message(u);
                tiles.take(u, &message).then(|| message[1])
            })
            .collect();
        (sent, tiles.queue.lock().tiles.len().saturating_sub(before))
    }

    fn tile(stamp: u32, y: u16, more: bool) -> StillUpdate {
        StillUpdate::Tile {
            stamp,
            width: 64,
            height: 48,
            rect: [0, y, 64, 16],
            png: vec![1; 100],
            more,
        }
    }

    fn restart(stamp: u32) -> StillUpdate {
        StillUpdate::Restart {
            stamp,
            width: 64,
            height: 48,
        }
    }

    #[test]
    fn a_restart_sends_a_page_only_the_tiles_it_does_not_hold() {
        let screen = |stamp| {
            [
                tile(stamp, 0, true),
                tile(stamp, 16, true),
                tile(stamp, 32, false),
            ]
        };
        let page = StillTiles::default();
        assert_eq!(
            taken(&page, &[restart(1)]),
            (vec![2], 0),
            "a page that joins is reset"
        );
        assert_eq!(taken(&page, &screen(1)), (vec![], 3));
        assert_eq!(taken(&page, &[restart(2)]), (vec![], 0), "then follows");
        assert_eq!(
            taken(&page, &screen(2)),
            (vec![], 0),
            "and holds every tile"
        );
        // A change behind the middle tile: it goes, and the end the page waits for with it.
        let clear = StillUpdate::Clear {
            stamp: 3,
            width: 64,
            height: 48,
            rects: vec![[16, 16, 16, 16]],
        };
        assert_eq!(taken(&page, &[clear, restart(4)]), (vec![1], 0));
        assert_eq!(taken(&page, &screen(4)), (vec![], 2));
        assert_eq!(
            page.queue.lock().tiles.back().map(|t| (t.stamp, t.ends)),
            Some((4, true))
        );
        // A page that missed an update shows what nothing here knows of.
        page.miss();
        assert_eq!(taken(&page, &[restart(5)]), (vec![2], 0));
        assert_eq!(taken(&page, &screen(5)), (vec![], 3));
        page.follow("");
        assert_eq!(taken(&page, &[restart(6)]), (vec![], 0));
        page.follow("display2");
        assert_eq!(
            taken(&page, &[restart(7)]),
            (vec![2], 0),
            "another display's screen"
        );
    }

    #[test]
    fn a_tile_wholly_changed_before_it_went_is_dropped_and_its_refresh_ended() {
        let tiles = StillTiles::default();
        tiles.set_parts();
        for (n, more) in [(1, true), (2, true), (3, false)] {
            tiles.push(message(n, 100), 5, [0, u16::from(n) * 16, 64, 16], more);
        }
        // Half of the second tile, then its other half and the third; the first is on its way.
        let mut sent = vec![tiles.part(60).unwrap()];
        tiles.clear(6, &[[0, 32, 32, 16]]);
        assert_eq!(tiles.queue.lock().tiles.len(), 3, "half of a tile shows");
        tiles.clear(7, &[[32, 32, 32, 16], [0, 48, 64, 16]]);
        sent.extend(rest(&tiles, 60));
        assert_eq!(
            joined(&sent),
            (vec![message(1, 100)], vec![5]),
            "the tile left, then the end its refresh lost"
        );

        tiles.push(message(4, 100), 8, [0, 0, 64, 16], true);
        tiles.push(message(5, 100), 8, [0, 16, 64, 16], false);
        let sent = rest(&tiles, 100);
        assert_eq!(joined(&sent).1, [] as [u32; 0], "its own last tile ends it");

        tiles.push(message(6, 100), 9, [0, 0, 64, 16], false);
        tiles.clear(9, &[[0, 0, 64, 16]]);
        assert_eq!(
            tiles.queue.lock().tiles.len(),
            1,
            "a clear no later than it"
        );
        tiles.clear(10, &[[0, 0, 64, 16]]);
        assert!(tiles.part(100).is_none(), "nothing of it went: no end");

        tiles.push(message(7, 100), 11, [0, 0, 64, 16], false);
        let part = tiles.part(60).unwrap();
        tiles.clear(12, &[[0, 0, 64, 16]]);
        tiles.push(message(8, 50), 13, [0, 0, 64, 16], false);
        let sent: Vec<Bytes> = std::iter::once(part).chain(rest(&tiles, 60)).collect();
        assert_eq!(
            joined(&sent).0,
            [message(8, 50)],
            "the part of a dropped tile joins nothing"
        );
    }

    #[test]
    fn a_page_that_joins_no_parts_is_sent_every_tile_whole() {
        let tiles = StillTiles::default();
        tiles.push(message(1, 2500), 5, [0, 0, 64, 16], false);
        tiles.clear(6, &[[0, 0, 64, 16]]);
        assert_eq!(tiles.tile(), Some(message(1, 2500)));
        tiles.push(message(2, 100), 7, [0, 0, 64, 16], false);
        tiles.reset();
        assert_eq!(tiles.tile(), None, "a reset drops what waits");
    }

    /// Ten seconds of parts over a path of `rate` bytes a second with `rtt` of round trip, and
    /// `jitter(n)` more for the n-th, in order: the bytes delivered a second over the last eight,
    /// and the mean and the most a byte sent then would have waited behind them.
    fn run(rate: f64, rtt: f64, jitter: impl Fn(usize) -> f64) -> (f64, f64, f64) {
        let mut window = StillWindow::default();
        let mut out: VecDeque<(usize, f64, f64)> = VecDeque::new();
        let (mut free, mut last, mut now, mut n) = (0f64, 0f64, 0f64, 0);
        let (mut bytes, mut waits) = (0usize, Vec::new());
        while now < 10.0 {
            while out.front().is_some_and(|o| o.2 <= now) {
                let (len, sent, _) = out.pop_front().unwrap();
                window.answered(len, now - sent, now);
                if now > 2.0 {
                    bytes += len;
                }
            }
            while window.room() {
                let len = window.part();
                free = free.max(now) + len as f64 / rate;
                last = last.max(free + rtt + jitter(n));
                n += 1;
                window.sent(len, now);
                out.push_back((len, now, last));
            }
            if now > 2.0 {
                waits.push((free - now).max(0.0));
            }
            now += 0.0005;
        }
        let mean = waits.iter().sum::<f64>() / waits.len() as f64;
        (
            bytes as f64 / 8.0,
            mean,
            waits.into_iter().fold(0.0, f64::max),
        )
    }

    #[test]
    fn the_window_fills_a_path_and_queues_little_on_it() {
        for (rate, rtt) in [(125e3, 0.04), (375e3, 0.04), (2.5e6, 0.1), (2.5e6, 0.02)] {
            let (got, mean, most) = run(rate, rtt, |_| 0.0);
            assert!(got > 0.8 * rate, "{rate} at {rtt}: {got} bytes a second");
            // The least window is more than the narrowest of these holds in `QUEUE_S`.
            let least = QUEUE_S.max(WINDOW_MIN / rate);
            assert!(
                mean < 1.5 * least && most < 4.0 * least,
                "{rate} at {rtt}: {mean} s of queue, {most} at the most"
            );
        }
    }

    #[test]
    fn jitter_is_no_queue() {
        // Up to 24 ms over a 20 ms round trip, most of it little.
        let jitter = |n: usize| 0.024 * ((n * 7919 % 101) as f64 / 100.0).powi(2);
        let (got, ..) = run(6.25e6, 0.02, jitter);
        assert!(got > 2e6, "{got} bytes a second");
    }
}
