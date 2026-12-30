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
//! enough on the path that a frame behind them waits `QUEUE_S` for them at most. Each block needs
//! only the first tile to cover it since its last clear. When all the blocks a tile adds change
//! again, the rest of that tile can be dropped, even if its edges are still on screen. A page
//! that joins no parts takes whole tiles, each once it took the one before.
//!
//! A page that also says `_stillresume,1` can clear a late tile where it changed and
//! replace a cached image even if the stamp and coverage repeat. Only such a page
//! joining parts, caught up before a change, gets the optional group of unchanged
//! PNGs that can follow it ([`distribute`]). The change keeps its own end.
//!
//! A page that can resume a saved refresh keeps its extra tiles behind new changes.
//! A clear brings the saved tiles it touches ahead of their replacements. The next
//! saved tile gets a turn after at most two consecutive changes on a busy path.
//! That lets a small edit pass the background after the initial change and still
//! lets the background advance when new changes keep coming.

use std::collections::{HashSet, VecDeque};
use std::time::Duration;

use bytes::Bytes;
use pixelflux::sink::StillUpdate;

/// The opcode of a still message (`ws::protocol::OPCODE_STILL`).
const OPCODE: u8 = 0x08;
/// The kind of a part of a tile's message: a flag byte (`FIRST`, `LAST`), then the part. A first
/// part drops what the page held of a message before it.
const KIND_PART: u8 = 4;
/// End of a dropped or interrupted refresh, then its `u32` stamp: the page
/// shows the tiles it got.
const KIND_END: u8 = 5;
const FIRST: u8 = 1;
const LAST: u8 = 2;

/// Side of the blocks tiles and clears are counted in (`pixelflux::still`).
const BLOCK: usize = 16;

/// What the parts on a path may make a message behind them wait, in seconds.
const QUEUE_S: f64 = 0.015;
/// The most tiles queued for one page, in bytes: four of the largest refreshes
/// (`pixelflux::still`).
const QUEUED_MAX: usize = 16 << 20;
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
    /// The tile's place in blocks.
    at: [usize; 4],
    /// Blocks first supplied by this tile and still current. Only an end marker has no mask.
    fresh: Vec<bool>,
    /// The bytes of it that went.
    sent: usize,
}

#[derive(Default)]
struct Queue {
    tiles: VecDeque<Queued>,
    /// Recovery tiles whose blocks are reserved alongside the ordinary queue.
    saved: VecDeque<Queued>,
    /// Ordinary groups started since the last saved tile took its turn.
    passed: u8,
    /// The page joins parts.
    parts: bool,
    /// The client also understands recovered tiles.
    resume_capable: bool,
    /// An invalidation while the change is being distributed cancels its saved tiles.
    revision: u64,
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

impl Queued {
    /// A later clear reaches at least part of this tile.
    fn touches(&self, rects: &[[u16; 4]]) -> bool {
        let [left, top, right, bottom] = self.at;
        rects.iter().any(|rect| {
            let [x, y, w, h] = rect.map(usize::from);
            x < right * BLOCK && left * BLOCK < x + w && y < bottom * BLOCK && top * BLOCK < y + h
        })
    }

    /// A clear can move a saved tile to the end of a shorter group.
    fn scheduled(mut self, more: bool) -> Self {
        self.ends = !more;
        if !more && self.message[1] != 0 {
            let mut last = Vec::from(self.message);
            last[1] = 0;
            self.message = last.into();
        }
        self
    }
}

/// A page joining parts can show the tiles it already got before the next change.
fn end_message(stamp: u32) -> Bytes {
    let mut message = vec![OPCODE, KIND_END];
    message.extend_from_slice(&stamp.to_be_bytes());
    message.into()
}

/// PixelFlux can append a second group after the end of a change. Only a
/// complete group of tiles with its own stamp can wait. Controls always go on.
fn recovery(updates: &[StillUpdate]) -> Option<(usize, u32)> {
    let first = updates
        .iter()
        .position(|u| matches!(u, StillUpdate::Tile { more: false, .. }))?;
    let StillUpdate::Tile { stamp: change, .. } = updates[first] else {
        return None;
    };
    let StillUpdate::Tile {
        stamp, more: false, ..
    } = *updates.last()?
    else {
        return None;
    };
    let tail = &updates[first + 1..];
    (stamp != change && tail.iter().enumerate().all(|(i, u)| {
        matches!(u, StillUpdate::Tile {stamp: s, more, ..} if *s == stamp && *more == (i + 1 < tail.len()))
    })).then_some((first + 1, stamp))
}

/// Distribute ordinary updates first. Only offer the extra PNGs to a
/// compatible page that was caught up before this change. Check again
/// under one lock in case of a clear, a reset or a display switch.
pub(crate) fn distribute<T>(
    pages: &[T],
    updates: &[StillUpdate],
    queue: impl Fn(&T) -> Option<&StillTiles>,
    mut send: impl FnMut(&T, &StillUpdate, &Bytes),
) {
    let (split, stamp) = recovery(updates).unwrap_or((updates.len(), 0));
    let (change, saved) = updates.split_at(split);
    let mut recipients = Vec::new();
    if !saved.is_empty() {
        for page in pages.iter().filter_map(queue) {
            let q = page.queue.lock();
            // Joining parts alone says nothing about invalidation or texture reuse.
            if q.parts
                && q.resume_capable
                && q.follows
                && q.saved.is_empty()
                && q.tiles.is_empty()
                && q.open.is_none()
                && q.begun.is_none()
            {
                recipients.push((page, q.revision));
            }
        }
    }
    for update in change {
        let message = crate::ws::protocol::still_message(update);
        for page in pages {
            send(page, update, &message);
        }
    }
    if recipients.is_empty() {
        return;
    }
    let mut tiles = Vec::with_capacity(saved.len());
    let mut extra = 0;
    for update in saved {
        let StillUpdate::Tile { rect, .. } = update else {
            return;
        };
        let message = crate::ws::protocol::still_message(update);
        extra += message.len();
        tiles.push((*rect, message));
    }
    for (page, revision) in recipients {
        let mut q = page.queue.lock();
        if q.revision == revision
            && q.follows
            && q.saved.is_empty()
            && q.queued() + extra <= QUEUED_MAX
        {
            q.passed = 0;
            let start = q.tiles.len();
            for (rect, message) in &tiles {
                q.push(message.clone(), stamp, *rect, false);
            }
            q.saved = q.tiles.split_off(start);
            drop(q);
            page.wake.notify_one();
        }
    }
}

impl Queue {
    fn queued(&self) -> usize {
        self.tiles.iter().map(|t| t.message.len()).sum()
    }

    /// Release only the blocks the saved tiles themselves supplied.
    fn discard_saved(&mut self) {
        for tile in self.saved.drain(..) {
            let [left, top, right, bottom] = tile.at;
            let blocks = (top..bottom).flat_map(|y| (left..right).map(move |x| [x, y]));
            for (block, owned) in blocks.zip(tile.fresh) {
                if owned {
                    self.held.remove(&block);
                }
            }
        }
    }

    /// Switch at the start of a group, even if the producer is still adding to it.
    /// Count starts so a path that drops every partial edit still serves the background.
    fn resume(&mut self) {
        let Some(saved) = self.saved.front() else {
            return;
        };
        if let Some(tile) = self.tiles.front() {
            if self.open.is_some() || tile.sent != 0 {
                return;
            }
            if tile.stamp == saved.stamp {
                self.passed = 0;
                return;
            }
            if self.passed < 2 {
                self.passed += 1;
                return;
            }
        } else if self.begun.is_some() {
            return;
        }
        self.passed = 0;
        if let Some(tile) = self.saved.pop_front() {
            self.tiles
                .push_front(tile.scheduled(!self.saved.is_empty()));
        }
    }

    /// Queue a tile if it adds coverage or closes a refresh the page needs.
    ///
    /// A tile already sent or in either queue supplies each block in `held`.
    /// Counting the same blocks again would keep a whole series of strips for their
    /// unchanged margins. A clear invalidates the changed blocks for both tiles.
    ///
    /// [`StillTiles::miss`] clears `held` but leaves the queue in place. The next restart resets
    /// the page and drops any tiles still queued.
    ///
    /// A page that has not taken `QUEUED_MAX` of them is left the video in their place.
    fn push(&mut self, message: Bytes, stamp: u32, rect: [u16; 4], more: bool) -> bool {
        let [x, y, w, h] = rect.map(usize::from);
        let (x0, y0) = (x / BLOCK, y / BLOCK);
        let (x1, y1) = ((x + w).div_ceil(BLOCK), (y + h).div_ceil(BLOCK));
        let mut fresh = vec![false; (x1 - x0) * (y1 - y0)];
        for (slot, b) in fresh.iter_mut().zip(blocks(rect)) {
            *slot = self.held.insert(b);
        }
        let ends = !more && self.begun == Some(stamp);
        let mut message = message;
        if !fresh.contains(&true) {
            if !ends {
                return false;
            }
            // The page can close a retry without repeating a saved PNG.
            if self.saved.iter().any(|tile| tile.at == [x0, y0, x1, y1]) {
                fresh.clear();
                message = end_message(stamp);
            }
        }
        let queued = self.queued();
        if queued + message.len() > QUEUED_MAX / 2
            && !self.saved.is_empty()
            && queued + message.len() + self.saved.iter().map(|t| t.message.len()).sum::<usize>()
                > QUEUED_MAX
        {
            self.discard_saved();
            for (slot, b) in fresh.iter_mut().zip(blocks(rect)) {
                *slot |= self.held.insert(b);
            }
        }
        if queued + message.len() > QUEUED_MAX {
            self.tiles.clear();
            self.open = None;
            self.begun = None;
            self.held.clear();
            self.follows = false;
            return false;
        }
        self.begun = more.then_some(stamp);
        self.tiles.push_back(Queued {
            message,
            stamp,
            ends: !more,
            at: [x0, y0, x1, y1],
            fresh,
            sent: 0,
        });
        true
    }
}

impl StillTiles {
    /// The page joins parts of a tile's message (`_stillparts,1`).
    pub fn set_parts(&self) {
        self.queue.lock().parts = true;
    }

    /// The page can invalidate a delayed tile and replace a cached picture
    /// even when the frame number and coverage repeat (`_stillresume,1`).
    pub fn set_resume(&self) {
        self.queue.lock().resume_capable = true;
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
                self.push(message.clone(), *stamp, *rect, *more);
                false
            }
            StillUpdate::Clear { stamp, rects, .. } => {
                if !rects.is_empty() {
                    self.clear(*stamp, rects);
                }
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
        queue.revision = queue.revision.wrapping_add(1);
        queue.follows = false;
        queue.saved.clear();
        queue.held.clear();
    }

    /// The updates that follow are `display`'s: a page that followed another missed some.
    pub fn follow(&self, display: &str) {
        if self.queue.lock().display != display {
            self.miss();
            display.clone_into(&mut self.queue.lock().display);
        }
    }

    fn push(&self, message: Bytes, stamp: u32, rect: [u16; 4], more: bool) {
        if self.queue.lock().push(message, stamp, rect, more) {
            self.wake.notify_one();
        }
    }

    /// Drop every tile queued: a reset made them stale.
    fn reset(&self) {
        let mut queue = self.queue.lock();
        queue.revision = queue.revision.wrapping_add(1);
        queue.saved.clear();
        queue.tiles.clear();
        queue.open = None;
        queue.begun = None;
        queue.held.clear();
        queue.follows = true;
    }

    /// Invalidate the changed blocks and, for a page that joins parts, drop tiles that no
    /// longer supply any block. End a refresh that loses its last tile behind what remains.
    ///
    /// The web overlay draws a PNG in full, then clears its invalidated blocks.
    /// Queue a partially invalidated band before its replacement, or those holes
    /// would erase newer pixels.
    fn clear(&self, stamp: u32, rects: &[[u16; 4]]) {
        let mut queue = self.queue.lock();
        queue.revision = queue.revision.wrapping_add(1);
        let mut hit = Vec::new();
        for _ in 0..queue.saved.len() {
            if let Some(tile) = queue.saved.pop_front() {
                if tile.touches(rects) {
                    hit.push(tile);
                } else {
                    queue.saved.push_back(tile);
                }
            }
        }
        let count = hit.len();
        for (i, tile) in hit.into_iter().enumerate() {
            queue.tiles.push_back(tile.scheduled(i + 1 < count));
        }
        if count > 0 {
            self.wake.notify_one();
        }
        for b in rects.iter().copied().flat_map(blocks) {
            queue.held.remove(&b);
        }
        if !queue.parts {
            return;
        }
        // A refresh is contiguous in the FIFO. Keep its end only while a complete tile
        // has already gone or one before it survives this clear.
        let mut open = queue.open;
        queue.tiles.retain_mut(|tile| {
            if tile.fresh.is_empty() {
                let needed = open == Some(tile.stamp);
                open = None;
                return needed;
            }
            // Stamps count up and wrap.
            if (stamp.wrapping_sub(tile.stamp) as i32) <= 0 {
                open = (!tile.ends).then_some(tile.stamp);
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
            if tile.fresh.contains(&true) {
                open = (!tile.ends).then_some(tile.stamp);
                return true;
            }
            if !tile.ends || open != Some(tile.stamp) {
                return false;
            }
            tile.message = end_message(tile.stamp);
            tile.fresh = Vec::new();
            tile.sent = 0;
            open = None;
            true
        });
    }

    /// Wait for a tile; false once `open` says the page's path closed.
    pub async fn ready(&self, open: impl Fn() -> bool) -> bool {
        loop {
            {
                let queue = self.queue.lock();
                if !queue.tiles.is_empty()
                    || (queue.begun.is_none() && (!queue.saved.is_empty() || queue.open.is_some()))
                {
                    return true;
                }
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
        queue.resume();
        if let Some(stamp) = queue.open
            && queue.begun != Some(stamp)
            && queue.tiles.front().is_none_or(|t| t.stamp != stamp)
        {
            queue.open = None;
            return Some(end_message(stamp));
        }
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

    /// A page that takes its tiles slower than the screen draws new ones is left the video, not
    /// queued for without end.
    #[test]
    fn a_page_far_behind_the_screen_is_queued_a_bounded_amount() {
        for parts in [false, true] {
            let tiles = StillTiles::default();
            if parts {
                tiles.set_parts();
            }
            let update = |stamp: u32| StillUpdate::Tile {
                stamp,
                width: 2048,
                height: 64,
                rect: [0, 0, 2048, 64],
                png: vec![1; 1 << 20],
                more: false,
            };
            let changed = |stamp: u32| StillUpdate::Clear {
                stamp,
                width: 2048,
                height: 64,
                // All but one block, so that no tile is without any.
                rects: vec![[16, 0, 2032, 64]],
            };
            for n in 0..100 {
                taken(&tiles, &[update(2 * n), changed(2 * n + 1)]);
                let queued: usize = {
                    let queue = tiles.queue.lock();
                    queue.tiles.iter().map(|t| t.message.len()).sum()
                };
                assert!(queued <= 17 << 20, "{parts}: {queued} bytes after {n}");
            }
            let (sent, _) = taken(&tiles, &[restart(300), update(301)]);
            assert_eq!(sent, [2], "{parts}: the next restart resets it");
            assert!(tiles.queue.lock().follows);
        }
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
    fn an_empty_clear_passes_a_partial_tile_without_dropping_coverage() {
        let page = StillTiles::default();
        page.set_parts();
        let update = tile(1, 0, false);
        assert_eq!(taken(&page, std::slice::from_ref(&update)), (vec![], 1));
        let mut sent = vec![page.part(32).unwrap()];
        let tick = StillUpdate::Clear {
            stamp: 1 << 30,
            width: 64,
            height: 48,
            rects: Vec::new(),
        };
        let message = crate::ws::protocol::still_message(&tick);
        assert_eq!(message.len(), 10);
        assert!(page.take(&tick, &message));
        sent.extend(rest(&page, 32));
        assert_eq!(
            joined(&sent).0,
            [crate::ws::protocol::still_message(&update)]
        );
        assert_eq!(taken(&page, &[tile(1 << 30, 0, false)]), (vec![], 0));
    }

    fn offer(page: &StillTiles, updates: &[StillUpdate]) {
        distribute(
            std::slice::from_ref(page),
            updates,
            |page| Some(page),
            |page, u, msg| {
                page.take(u, msg);
            },
        );
    }

    fn capable() -> StillTiles {
        let page = StillTiles::default();
        page.set_parts();
        page.set_resume();
        page.reset();
        page
    }

    fn recovering() -> StillTiles {
        let page = capable();
        offer(
            &page,
            &[tile(1, 0, false), tile(2, 16, true), tile(2, 32, false)],
        );
        page
    }

    fn wire(stamp: u32, y: u16, more: bool) -> Bytes {
        crate::ws::protocol::still_message(&tile(stamp, y, more))
    }

    #[test]
    fn only_a_page_that_can_resume_and_join_parts_gets_the_background() {
        let pages = [
            StillTiles::default(),
            StillTiles::default(),
            StillTiles::default(),
            capable(),
        ];
        pages[1].set_parts();
        pages[2].set_resume();
        for page in &pages {
            page.reset();
        }
        distribute(
            &pages,
            &[tile(1, 0, false), tile(2, 16, true), tile(2, 32, false)],
            |page| Some(page),
            |page, u, msg| {
                assert!(!page.take(u, msg));
            },
        );
        for page in &pages[..3] {
            assert!(page.queue.lock().saved.is_empty());
            assert!(!page.queue.lock().held.contains(&[0, 1]));
            if page.parts() {
                assert_eq!(joined(&rest(page, 50)), (vec![wire(1, 0, false)], vec![]));
            } else {
                assert_eq!(page.tile(), Some(wire(1, 0, false)));
                assert!(page.tile().is_none());
            }
            // A later ordinary tile in the skipped area must still get through.
            offer(page, &[tile(3, 16, false)]);
            assert_eq!(page.queue.lock().tiles.len(), 1);
        }
        assert_eq!(
            joined(&rest(&pages[3], 50)),
            (
                vec![wire(1, 0, false), wire(2, 16, true), wire(2, 32, false)],
                vec![]
            )
        );
    }

    #[test]
    fn a_new_change_goes_before_unrelated_saved_tiles() {
        let page = recovering();
        taken(&page, &[damage(3, [0, 0, 16, 16]), tile(4, 0, false)]);
        let messages = joined(&rest(&page, 50)).0;
        assert_eq!(
            messages,
            [
                wire(1, 0, false),
                wire(4, 0, false),
                wire(2, 16, true),
                wire(2, 32, false)
            ]
        );
    }

    #[test]
    fn a_change_interrupts_a_recovery_only_between_complete_tiles() {
        let page = recovering();
        assert_eq!(&page.part(200).unwrap()[3..], wire(1, 0, false));
        let first = page.part(40).unwrap();
        taken(&page, &[damage(3, [0, 0, 16, 16]), tile(4, 0, false)]);
        let last = page.part(200).unwrap();
        assert_eq!(joined(&[first, last]).0, [wire(2, 16, true)]);
        assert_eq!(
            &page.part(200).unwrap()[..],
            &[OPCODE, KIND_END, 0, 0, 0, 2]
        );
        assert_eq!(
            joined(&rest(&page, 50)),
            (vec![wire(4, 0, false), wire(2, 32, false)], vec![])
        );
        assert!(page.queue.lock().open.is_none());
    }

    #[test]
    fn a_clear_moves_only_the_band_that_would_erase_the_new_pixels() {
        let page = recovering();
        taken(&page, &[damage(3, [0, 32, 16, 16]), tile(4, 32, false)]);
        let messages = joined(&rest(&page, 50)).0;
        assert_eq!(
            messages,
            [
                wire(1, 0, false),
                wire(2, 32, false),
                wire(4, 32, false),
                wire(2, 16, false)
            ]
        );
    }

    #[test]
    fn an_interrupted_recovery_ends_once_when_its_last_tile_is_lost() {
        for missed in [false, true] {
            let page = recovering();
            assert!(page.part(200).is_some());
            assert!(page.part(200).is_some());
            if missed {
                page.miss();
            } else {
                taken(&page, &[damage(3, [0, 32, 64, 16])]);
            }
            assert_eq!(joined(&rest(&page, 50)), (vec![], vec![2]));
            page.reset();
            assert!(page.part(50).is_none());
        }
    }

    #[test]
    fn a_writer_caught_up_with_the_producer_waits_for_the_rest_of_the_change() {
        let page = recovering();
        assert!(page.part(200).is_some());
        taken(&page, &[damage(3, [0, 0, 64, 16]), tile(4, 0, true)]);
        assert!(page.part(200).is_some());
        assert!(page.part(200).is_none());
        taken(&page, &[tile(4, 0, false)]);
        assert_eq!(
            joined(&rest(&page, 50)),
            (
                vec![wire(4, 0, false), wire(2, 16, true), wire(2, 32, false)],
                vec![]
            )
        );
    }

    #[test]
    fn a_reset_drops_the_saved_tiles_and_a_trailing_clear_is_never_deferred() {
        let page = recovering();
        page.reset();
        assert!(page.part(200).is_none());
        page.push(message(1, 100), 3, [0, 0, 64, 16], false);
        offer(&page, &[tile(4, 16, false), damage(5, [0, 0, 16, 16])]);
        assert!(!page.queue.lock().held.contains(&[0, 0]));
        assert!(page.queue.lock().saved.is_empty());
    }

    #[test]
    fn the_largest_allowed_refresh_still_fits_with_its_message_headers() {
        let page = capable();
        let mut change = tile(1, 0, false);
        if let StillUpdate::Tile { png, .. } = &mut change {
            png.resize((8 << 20) - 100, 1);
        }
        offer(&page, &[change, tile(2, 16, false)]);
        assert!(page.part(8 << 20).is_some());
        assert_eq!(&page.part(200).unwrap()[3..], wire(2, 16, false));
    }

    #[test]
    fn a_stream_of_edits_cannot_starve_the_background() {
        let page = recovering();
        let mut sent = vec![page.part(200).unwrap()];
        for stamp in (4..=128).step_by(2) {
            taken(
                &page,
                &[damage(stamp - 1, [0, 0, 64, 16]), tile(stamp, 0, false)],
            );
            sent.push(page.part(200).unwrap());
        }
        let (whole, ends) = joined(&sent);
        assert_eq!(
            whole[..6],
            [
                wire(1, 0, false),
                wire(4, 0, false),
                wire(2, 16, true),
                wire(10, 0, false),
                wire(12, 0, false),
                wire(2, 32, false)
            ]
        );
        assert_eq!(&sent[3][..], &[OPCODE, KIND_END, 0, 0, 0, 2]);
        assert_eq!(ends, [2]);
        assert_eq!(whole.last(), Some(&wire(128, 0, false)));
        assert!(page.part(200).is_none());
    }

    #[test]
    fn a_background_turn_does_not_split_the_next_change_as_it_arrives() {
        let page = recovering();
        taken(&page, &[damage(3, [0, 0, 16, 16]), tile(4, 0, false)]);
        taken(&page, &[damage(5, [16, 0, 16, 16]), tile(6, 0, true)]);
        for expected in [wire(1, 0, false), wire(4, 0, false), wire(2, 16, true)] {
            assert_eq!(&page.part(200).unwrap()[3..], expected);
        }
        assert_eq!(
            &page.part(200).unwrap()[..],
            &[OPCODE, KIND_END, 0, 0, 0, 2]
        );
        assert_eq!(&page.part(200).unwrap()[3..], wire(6, 0, true));
        assert!(page.part(200).is_none());
        taken(&page, &[tile(6, 0, false)]);
        assert_eq!(
            joined(&rest(&page, 50)),
            (vec![wire(6, 0, false), wire(2, 32, false)], vec![])
        );
    }

    #[test]
    fn dropping_every_partial_edit_still_gives_the_saved_tiles_a_turn() {
        let page = recovering();
        let mut sent = vec![page.part(200).unwrap()];
        for stamp in (4..=24).step_by(2) {
            taken(
                &page,
                &[damage(stamp - 1, [0, 0, 64, 16]), tile(stamp, 0, false)],
            );
            sent.push(page.part(40).unwrap());
        }
        sent.extend(rest(&page, 40));
        assert_eq!(
            joined(&sent),
            (
                vec![
                    wire(1, 0, false),
                    wire(2, 16, true),
                    wire(2, 32, false),
                    wire(24, 0, false)
                ],
                vec![2]
            )
        );
    }

    #[test]
    fn a_full_retry_does_not_put_the_background_ahead_of_the_bottom_edit() {
        let page = recovering();
        taken(
            &page,
            &[
                damage(3, [0, 32, 16, 16]),
                restart(4),
                tile(5, 0, true),
                tile(5, 16, true),
                tile(5, 32, false),
            ],
        );
        assert_eq!(
            joined(&rest(&page, 50)),
            (
                vec![
                    wire(1, 0, false),
                    wire(2, 32, false),
                    wire(5, 32, false),
                    wire(2, 16, false),
                ],
                vec![]
            )
        );
    }

    #[test]
    fn a_full_retry_ends_before_the_saved_tiles_it_would_repeat() {
        let page = recovering();
        taken(
            &page,
            &[
                damage(3, [0, 0, 16, 16]),
                restart(4),
                tile(5, 0, true),
                tile(5, 16, true),
                tile(5, 32, false),
            ],
        );
        let sent = rest(&page, 200);
        assert_eq!(&sent[2][..], &[OPCODE, KIND_END, 0, 0, 0, 5]);
        assert_eq!(
            joined(&sent),
            (
                vec![
                    wire(1, 0, false),
                    wire(5, 0, true),
                    wire(2, 16, true),
                    wire(2, 32, false),
                ],
                vec![5]
            )
        );
    }

    #[test]
    fn dropping_the_background_frees_its_blocks_and_keeps_the_change() {
        let page = recovering();
        assert!(page.part(200).is_some());
        taken(&page, &[damage(3, [0, 0, 16, 16])]);
        page.push(
            Bytes::from(vec![0; QUEUED_MAX - 120]),
            4,
            [0, 0, 64, 32],
            false,
        );
        let q = page.queue.lock();
        assert!(q.follows);
        assert!(q.saved.is_empty());
        assert_eq!(q.held.len(), 8);
        for x in 0..4 {
            assert!(q.held.contains(&[x, 0]));
            assert!(q.held.contains(&[x, 1]));
            assert!(!q.held.contains(&[x, 2]));
        }
    }

    #[test]
    fn a_recovery_cannot_follow_a_reset_or_a_clear_during_distribution() {
        for reset in [false, true] {
            let page = capable();
            distribute(
                std::slice::from_ref(&page),
                &[tile(1, 0, false), tile(2, 16, false)],
                |page| Some(page),
                |page, u, msg| {
                    page.take(u, msg);
                    if reset {
                        page.reset();
                    } else {
                        page.clear(3, &[[0, 16, 16, 16]]);
                    }
                },
            );
            assert!(page.queue.lock().saved.is_empty());
            assert!(!page.queue.lock().held.contains(&[0, 1]));
        }
    }

    #[test]
    fn an_empty_clear_before_a_change_keeps_the_saved_group() {
        let page = capable();
        let marker = StillUpdate::Clear {
            stamp: 0,
            width: 64,
            height: 48,
            rects: Vec::new(),
        };
        let mut controls = 0;
        distribute(
            std::slice::from_ref(&page),
            &[marker, tile(u32::MAX, 0, false), tile(0, 16, false)],
            |page| Some(page),
            |page, u, msg| {
                if page.take(u, msg) {
                    assert_eq!(msg.len(), 10);
                    controls += 1;
                }
            },
        );
        assert_eq!(controls, 1);
        assert_eq!(
            joined(&rest(&page, 50)).0,
            [wire(u32::MAX, 0, false), wire(0, 16, false)]
        );
    }

    #[test]
    fn a_change_reaches_both_pages_but_its_saved_tiles_only_the_idle_one() {
        let pages = [capable(), capable()];
        let busy = &pages[0];
        busy.push(
            Bytes::from(vec![0; QUEUED_MAX - 120]),
            1,
            [0, 0, 64, 16],
            false,
        );
        let change = tile(2, 16, false);
        let saved = tile(3, 32, false);
        distribute(
            &pages,
            &[change, saved],
            |page| Some(page),
            |page, u, msg| {
                assert!(!page.take(u, msg));
            },
        );
        assert_eq!(pages[1].queue.lock().saved.len(), 1);
        assert!(pages[1].part(200).is_some());
        assert!(pages[1].part(200).is_some());
        for (page, stamps) in pages.iter().zip([&[1, 2][..], &[]]) {
            let queue = page.queue.lock();
            assert_eq!(
                queue.tiles.iter().map(|t| t.stamp).collect::<Vec<_>>(),
                stamps
            );
            assert!(queue.follows);
            assert!(queue.begun.is_none());
            assert!(queue.held.contains(&[0, 1]));
        }
        assert!(!busy.queue.lock().held.contains(&[0, 2]));
        assert!(pages[1].queue.lock().held.contains(&[0, 2]));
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

    fn damage(stamp: u32, rect: [u16; 4]) -> StillUpdate {
        StillUpdate::Clear {
            stamp,
            width: 64,
            height: 48,
            rects: vec![rect],
        }
    }

    #[test]
    fn unchanged_edges_do_not_keep_every_refresh_of_the_middle_queued() {
        for delivered in [false, true] {
            let page = StillTiles::default();
            page.set_parts();
            taken(&page, &[tile(1, 0, false)]);
            if delivered {
                assert_eq!(joined(&rest(&page, 50)).0.len(), 1);
            }
            for stamp in (3..=101).step_by(2) {
                taken(
                    &page,
                    &[damage(stamp - 1, [16, 0, 32, 16]), tile(stamp, 0, false)],
                );
            }
            let mut expected = Vec::new();
            if !delivered {
                expected.push(crate::ws::protocol::still_message(&tile(1, 0, false)));
            }
            expected.push(crate::ws::protocol::still_message(&tile(101, 0, false)));
            assert_eq!(joined(&rest(&page, 50)), (expected, vec![]));
        }
    }

    #[test]
    fn a_partly_sent_replacement_ends_its_refresh_when_its_only_new_block_changes() {
        let page = StillTiles::default();
        page.set_parts();
        taken(&page, &[tile(1, 16, false)]);
        let _ = rest(&page, 50);
        taken(
            &page,
            &[
                damage(2, [16, 16, 16, 16]),
                tile(3, 0, true),
                tile(3, 16, false),
            ],
        );
        let mut sent = vec![page.part(200).unwrap(), page.part(40).unwrap()];
        taken(&page, &[damage(4, [16, 16, 16, 16]), tile(5, 16, false)]);
        sent.extend(rest(&page, 50));
        assert_eq!(
            joined(&sent),
            (
                vec![
                    crate::ws::protocol::still_message(&tile(3, 0, true)),
                    crate::ws::protocol::still_message(&tile(5, 16, false)),
                ],
                vec![3],
            )
        );
        assert_eq!(sent[2][1], KIND_END);
        assert_eq!(sent[3][2], FIRST);
    }

    #[test]
    fn a_replacement_keeps_its_other_new_block_until_that_block_changes_too() {
        let page = StillTiles::default();
        page.set_parts();
        let wide = StillUpdate::Tile {
            stamp: 3,
            width: 64,
            height: 48,
            rect: [16, 16, 48, 32],
            png: vec![3; 100],
            more: false,
        };
        taken(&page, &[tile(1, 16, true), tile(1, 32, false)]);
        let _ = rest(&page, 200);
        taken(
            &page,
            &[
                damage(2, [16, 16, 16, 16]),
                damage(2, [48, 32, 16, 16]),
                wide,
            ],
        );
        taken(&page, &[damage(4, [16, 16, 16, 16])]);
        assert_eq!(page.queue.lock().tiles.len(), 1);
        taken(&page, &[damage(5, [48, 32, 16, 16])]);
        assert!(page.part(200).is_none());
    }

    #[test]
    fn an_end_waits_only_while_something_of_its_refresh_will_reach_the_page() {
        for started in [false, true] {
            let page = StillTiles::default();
            page.set_parts();
            taken(&page, &[tile(1, 0, true), tile(1, 16, false)]);
            if started {
                assert_eq!(page.part(200).unwrap()[2], FIRST | LAST);
            }
            taken(&page, &[damage(2, [0, 16, 64, 16])]);
            assert_eq!(page.queue.lock().tiles.back().unwrap().message[1], KIND_END);
            taken(&page, &[damage(3, [0, 0, 64, 16])]);
            if started {
                assert_eq!(page.part(200).unwrap()[1], KIND_END);
            }
            assert!(page.part(200).is_none());
        }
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

        tiles.clear(9, &[[0, 0, 64, 16]]);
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
