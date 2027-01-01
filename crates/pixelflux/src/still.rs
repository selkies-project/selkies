/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The exact pixels of a still screen, beside a 4:2:0 video stream. No quantizer of a 4:2:0
//! stream restores the chroma it subsampled, so colored text and thin lines stay inexact however
//! far the paint-over refines a still screen. This module sends the captured picture as well, as
//! lossless tiles the consumer lays over the video ([`StillUpdate`]), and says where the picture
//! changed since, where the consumer drops them. The video itself is unchanged.
//!
//! The frame is a grid of `BLOCK`-pixel blocks. A dirty block needs reading. A covered block
//! may still be on a page, even while dirty for a replay. Damage marks its blocks dirty,
//! and the covered ones among them are cleared, in that frame's [`StillUpdate::Clear`], which the
//! capture hands over before the frame's stripes. Once no damage came for `STILL_AFTER`, at most
//! every `REFRESH_EVERY`, the dirty blocks' bounding rectangle is read from the frame and encoded
//! on a thread of its own, in tiles of at most `TILE_PIXELS` that hold a dirty block: the
//! first time the whole frame, then only what changed. A refresh compressing past its byte limit is
//! skipped. The smallest PNGs of the last such refresh are kept within one MiB. The next change
//! takes those with it that nothing changed since, as far as the same byte limit goes: its own
//! tiles close their group first, then the unchanged ones close a second group. Damage cancels
//! a refresh and brings all its tiles back for another try. If that retry is too large, the worker tries
//! the change alone when it fits in one tile, using the pixels it already has. A request to send
//! every tile again keeps the pending changes separate. If the whole picture is too large,
//! try those changes from the same read, reusing their PNGs where the tiles coincide.
//! Where the GPU holds the frames, the rectangle is read back in bands, one a render tick
//! that changed nothing
//! ([`StillRead`]): the renderer draws the next frame only once the band before it crossed, so a
//! band bounds what a refresh can cost a change arriving meanwhile, and that change gives the
//! rest of the refresh up. A refresh's last tile says
//! it ends the refresh, so the consumer shows the refresh as one change, not tile by tile as the
//! transport paces them onto its path. PNG at deflate's fast level
//! was measured against lossless WebP and QOI on 1080p and 4K editors: it encodes faster than
//! WebP, Chromium, Firefox and WebKit decode it 1.6 to 2 times faster, and it costs 13 to 19
//! percent more bytes; QOI has no browser decoder.
//!
//! Every update carries the frame it describes (`stamp`, counted across every capture of the
//! process, wrapping at 32 bits). Consumers order nearby stamps by their signed difference.
//! Even on a quiet screen a clear with no rectangles counts off each quarter turn for them.
//! Unlike a reset it leaves the exact pixels in place, even where another refresh would be
//! over budget. A tile is dropped here where damage reached one of its blocks after the frame
//! it was read from, and the consumer drops one that a later clear reaches.
//! A resize starts over with [`StillUpdate::Reset`], as a capture's first frame
//! does. A requested key frame, or a request for the tiles alone, comes of a page joining or
//! resynchronizing: every tile is sent again after a [`StillUpdate::Restart`], which leaves those
//! on the pages that follow the screen standing. Every capture hands its
//! consumer one ahead of its first frame too ([`opening`]), whether it sends tiles or not: the
//! consumer may still show those of the capture it replaced.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use crate::geometry::{Physical, Rectangle};
use rayon::prelude::*;

use crate::computer_use::{GpuReadback, READBACK_TIMEOUT};

/// Side of the square blocks damage, clears, and tiles are counted in, in pixels.
const BLOCK: i32 = 16;

/// How long a screen goes without damage before it is refreshed.
const STILL_AFTER: Duration = Duration::from_millis(300);

/// The shortest interval between two refreshes.
const REFRESH_EVERY: Duration = Duration::from_millis(500);

/// The most pixels one tile carries: 16 rows of a 4K-wide refresh, about 30 kB of text, and at
/// most 192 kB of RGB, within the 256 kB message a browser's data channel takes.
const TILE_PIXELS: i32 = 64 * 1024;

/// The default limit on the combined PNG payload of one refresh, in MiB.
pub const DEFAULT_MAX_MIB: u8 = 4;

/// How long the bands of a refresh read off the GPU are spread over, one a render tick.
const READ_OVER: Duration = Duration::from_millis(67);

/// The fewest pixels a band is worth: 2 MiB, about 50 microseconds across PCIe 4.0.
const BAND_PIXELS: i32 = 512 * 1024;

/// The bytes of such a band.
pub(crate) const BAND_BYTES: usize = BAND_PIXELS as usize * 4;

/// The frames every capture of the process saw, which stamps each update.
static FRAMES: AtomicU32 = AtomicU32::new(0);

/// One update to the consumer's lossless picture of a `width` x `height` frame, in its pixels.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StillUpdate {
    /// The exact pixels of a rectangle, as an opaque 8-bit RGB or indexed PNG, read from frame `stamp`.
    Tile {
        stamp: u32,
        width: u16,
        height: u16,
        rect: [u16; 4],
        png: Vec<u8>,
        /// More tiles of its refresh follow: the consumer shows a refresh's tiles together, once
        /// the one that ends it came.
        more: bool,
    },
    /// Rectangles (`x, y, width, height`) frame `stamp` changed: what lies there is stale.
    /// An empty list advances the frame count without clearing a pixel.
    Clear {
        stamp: u32,
        width: u16,
        height: u16,
        rects: Vec<[u16; 4]>,
    },
    /// Nothing held is valid from frame `stamp` on.
    Reset { stamp: u32, width: u16, height: u16 },
    /// Every tile is sent again from frame `stamp` on, though nothing changed: a reset for a
    /// consumer that joined since the last one or missed an update, and nothing to one that did
    /// not, which holds what the tiles show.
    Restart { stamp: u32, width: u16, height: u16 },
}

/// What a `width` x `height` capture hands its consumer first: nothing an earlier one sent holds.
pub fn opening(width: i32, height: i32) -> Vec<StillUpdate> {
    vec![StillUpdate::Reset {
        stamp: next_stamp(),
        width: wire(width),
        height: wire(height),
    }]
}

/// The stamp of the next frame of any capture.
fn next_stamp() -> u32 {
    FRAMES.fetch_add(1, Ordering::Relaxed).wrapping_add(1)
}

/// Where a capture hands its updates, on its encode thread.
pub type StillSink = Box<dyn FnMut(Vec<StillUpdate>) + Send>;

/// A frame's pixels as the capture holds them: rows of four bytes a pixel from the frame's
/// origin, BGRA or RGBA.
#[derive(Clone, Copy)]
pub struct StillPixels<'a> {
    pub data: &'a [u8],
    pub stride: usize,
    pub rgba: bool,
}

/// A refresh on its way through the encode thread.
struct Job {
    stamp: u32,
    /// The tiles to encode, in frame pixels.
    tiles: Vec<Rectangle<i32, Physical>>,
    /// The refresh's bounding rectangle and its pixels, `stride` bytes a row.
    rect: Rectangle<i32, Physical>,
    pixels: Vec<u8>,
    stride: usize,
    rgba: bool,
    cancel: Arc<AtomicBool>,
}

/// The rectangle to read and its tiles in scan order.
type Plan = (Rectangle<i32, Physical>, Vec<Rectangle<i32, Physical>>);

/// A refresh for the encode thread and the smaller plans to try from the same read.
struct Asked {
    job: Job,
    bands: Option<mpsc::Receiver<GpuReadback>>,
    /// The damage alone if a replay exceeds the limit.
    damage: Option<Plan>,
    /// A small change that interrupted a previous refresh.
    change: Option<Rectangle<i32, Physical>>,
}

/// The rectangle of a refresh to read off the GPU, for the thread that renders: it reads
/// [`next_band`](Self::next_band) from a frame that changed nothing since the refresh was asked
/// for and [`push`](Self::push)es it, until none is left. Dropped before that, as on a change, it
/// cancels the refresh.
pub struct StillRead {
    rect: Rectangle<i32, Physical>,
    /// The rows read so far.
    rows: i32,
    bands: mpsc::Sender<GpuReadback>,
    cancel: Arc<AtomicBool>,
}

impl StillRead {
    /// The band to read this tick, at a tick every `period`; `None` once the refresh is read or
    /// canceled.
    pub fn next_band(&self, period: Duration) -> Option<Rectangle<i32, Physical>> {
        let left = self.rect.size.h - self.rows;
        if left <= 0 || self.cancel.load(Ordering::Relaxed) {
            return None;
        }
        let ticks = (READ_OVER.as_secs_f64() / period.as_secs_f64().max(1e-3)) as i32;
        let rows = (self.rect.size.h as u32).div_ceil(ticks.max(1) as u32) as i32;
        let rows = rows.max(BAND_PIXELS / self.rect.size.w.max(1)).min(left);
        Some(Rectangle::new(
            (self.rect.loc.x, self.rect.loc.y + self.rows).into(),
            (self.rect.size.w, rows).into(),
        ))
    }

    /// Hand over the readback of the band `next_band` gave.
    pub fn push(&mut self, band: Rectangle<i32, Physical>, read: GpuReadback) {
        if self.bands.send(read).is_ok() {
            self.rows += band.size.h;
        }
    }

    /// Give the refresh up for good: its region is left to the video until it changes again.
    pub fn leave(mut self) {
        self.rows = self.rect.size.h;
    }
}

impl Drop for StillRead {
    fn drop(&mut self) {
        if self.rows < self.rect.size.h {
            self.cancel.store(true, Ordering::Relaxed);
        }
    }
}

/// A refresh's tiles: where each lies in the frame, and its PNG.
type Encoded = Vec<(Rectangle<i32, Physical>, Vec<u8>)>;

/// What was kept of the last rejected refresh, the smallest first.
struct Pending {
    stamp: u32,
    tiles: Encoded,
}

/// The byte limit for PNGs saved from one rejected refresh.
const SAVED_BYTES: usize = 1 << 20;

/// The smallest PNGs of a rejected refresh without another plan to try.
fn keep(tiles: Encoded) -> Encoded {
    candidates(tiles, &[], None)
}

/// Keep the smallest PNGs that could fit alongside either retry, skipping photographs
/// that cost more than a byte per pixel. Each plan needs at most one MiB. Keep the
/// single change itself too if it would fit when neither retry succeeds.
fn candidates(
    mut tiles: Encoded,
    damage: &[Rectangle<i32, Physical>],
    change: Option<Rectangle<i32, Physical>>,
) -> Encoded {
    tiles.retain(|(r, png)| png.len() as i64 <= i64::from(r.size.w) * i64::from(r.size.h));
    tiles.sort_unstable_by_key(|(_, png)| png.len());
    let mut background = 0;
    let mut fallback = 0;
    tiles.retain_mut(|(rect, png)| {
        let shared = includes(damage, *rect);
        if !shared {
            background += png.len();
        }
        let with_tile = fallback + png.len();
        if Some(*rect) != change {
            fallback = with_tile;
        }
        let keep = with_tile <= SAVED_BYTES || (!shared && background <= SAVED_BYTES);
        if keep {
            png.shrink_to_fit();
        }
        keep
    });
    tiles
}

/// A plan is in scan order. Only an exact match supplies a whole strip.
fn includes(plan: &[Rectangle<i32, Physical>], rect: Rectangle<i32, Physical>) -> bool {
    let key = |r: &Rectangle<i32, Physical>| (r.loc.y, r.loc.x, r.size.h, r.size.w);
    plan.binary_search_by_key(&key(&rect), key).is_ok()
}

/// A page following a restart still needs clears for its old tiles. A joining
/// page can only have tiles published since that restart. Saved tiles count as old ones: only
/// some pages take them, the rest still wait for the next refresh there.
#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
enum Coverage {
    #[default]
    Missing,
    Previous,
    Current,
}

/// What a refresh came to, including any change that fit on its own.
struct Done {
    stamp: u32,
    tiles: Option<Encoded>,
    /// Damage before collection still cancels the whole retry, even if its small change fit.
    rejected: Option<Encoded>,
}

/// A refresh in flight. Its tiles are the work to restore if interrupted, excluding
/// anything read only to send the whole picture again.
struct InFlight {
    stamp: u32,
    tiles: Vec<Rectangle<i32, Physical>>,
    cancel: Arc<AtomicBool>,
}

/// One capture's lossless picture of its still screen (the module docblock).
pub struct StillRefresh {
    max_bytes: usize,
    width: i32,
    height: i32,
    cols: usize,
    dirty: Vec<bool>,
    /// Send the whole picture, keeping the actual damage in `dirty` until the read.
    replay: bool,
    covered: Vec<Coverage>,
    /// The last frame whose damage reached each block.
    changed_at: Vec<u32>,
    stamp: u32,
    /// Last reset or quarter turn reported to every page, even one that skips restarts.
    anchor: u32,
    last_change: Instant,
    last_refresh: Option<Instant>,
    /// The frame of the first canceled refresh whose tiles we are trying again.
    retry_since: Option<u32>,
    pending: Option<Pending>,
    in_flight: Option<InFlight>,
    /// A finished refresh taken off the worker ahead of `collect` (`settle`).
    ready: Option<Done>,
    worker: Option<(mpsc::Sender<Asked>, mpsc::Receiver<Done>)>,
}

impl Default for StillRefresh {
    fn default() -> Self {
        Self::with_max_mib(DEFAULT_MAX_MIB)
    }
}

impl StillRefresh {
    /// Limit each refresh to `mib` MiB of PNG data, clamped to 1 through 8.
    pub fn with_max_mib(mib: u8) -> Self {
        Self {
            max_bytes: usize::from(mib.clamp(1, 8)) << 20,
            width: 0,
            height: 0,
            cols: 0,
            dirty: Vec::new(),
            replay: false,
            covered: Vec::new(),
            changed_at: Vec::new(),
            stamp: 0,
            anchor: 0,
            last_change: Instant::now(),
            last_refresh: None,
            retry_since: None,
            pending: None,
            in_flight: None,
            ready: None,
            worker: None,
        }
    }

    /// One captured `width` x `height` frame at `now`: the rectangles it changed (`None` for all
    /// of it), its pixels where the host holds them, and whether a key frame, or every tile again,
    /// was asked for. The updates go to the consumer ahead of the frame's stripes.
    pub fn frame(
        &mut self,
        width: i32,
        height: i32,
        changed: Option<&[Rectangle<i32, Physical>]>,
        pixels: Option<StillPixels<'_>>,
        restart: bool,
        now: Instant,
    ) -> Vec<StillUpdate> {
        let previous = self.stamp;
        self.stamp = next_stamp();
        let mut out = Vec::new();
        let (w, h) = (wire(width), wire(height));
        if width != self.width || height != self.height {
            self.restart(width, height);
            out.push(StillUpdate::Reset {
                stamp: self.stamp,
                width: w,
                height: h,
            });
        } else {
            self.advance(previous, w, h, &mut out);
            if restart {
                // A page that follows the screen still needs a clear where it changes.
                if let Some(job) = self.abandon() {
                    self.restore(job);
                }
                self.replay = !self.dirty.is_empty();
                for block in &mut self.covered {
                    if *block == Coverage::Current {
                        *block = Coverage::Previous;
                    }
                }
                out.push(StillUpdate::Restart {
                    stamp: self.stamp,
                    width: w,
                    height: h,
                });
            }
        }
        let whole = [Rectangle::new((0, 0).into(), (width, height).into())];
        let changed = changed.unwrap_or(&whole);
        let mut cleared = vec![false; self.dirty.len()];
        let mut any = false;
        for rect in changed {
            for i in self.blocks(*rect) {
                any = true;
                self.dirty[i] = true;
                self.changed_at[i] = self.stamp;
                cleared[i] |= std::mem::take(&mut self.covered[i]) != Coverage::Missing;
            }
        }
        if any {
            self.last_change = now;
            if let Some(job) = &self.in_flight
                && (self.replay
                    || job
                        .tiles
                        .iter()
                        .any(|b| changed.iter().any(|r| r.overlaps(*b))))
            {
                job.cancel.store(true, Ordering::Relaxed);
            }
        }
        let rects = self.runs(&cleared);
        if !rects.is_empty() {
            out.push(StillUpdate::Clear {
                stamp: self.stamp,
                width: w,
                height: h,
                rects,
            });
        }
        self.collect(w, h, &mut out);
        if self.wants_pixels(now)
            && let Some(pixels) = pixels
        {
            self.refresh(pixels, now);
        }
        out
    }

    /// Keep consecutive observations less than half a turn apart. A paused capture can
    /// miss several quarter turns while others run. Add its gap to the distance already
    /// travelled in a wider type so their sum can cross zero without losing a turn.
    fn advance(&mut self, previous: u32, width: u16, height: u16, out: &mut Vec<StillUpdate>) {
        const STEP: u32 = 1 << 30;
        let gap = u64::from(self.stamp.wrapping_sub(previous));
        let expired = |stamp| u64::from(previous.wrapping_sub(stamp)) + gap >= 1 << 31;
        // Bound the interval in which the saved PNGs need a damage check.
        self.pending.take_if(|pending| expired(pending.stamp));
        // A read left pending across a long pause would itself be ambiguous to the
        // receiver. Read those tiles again, keeping what the page already shows.
        if let Some(job) = self.in_flight.take_if(|job| expired(job.stamp)) {
            job.cancel.store(true, Ordering::Relaxed);
            self.restore(job);
        }
        let elapsed = u64::from(previous.wrapping_sub(self.anchor)) + gap;
        for _ in 0..elapsed / u64::from(STEP) {
            self.anchor = self.anchor.wrapping_add(STEP);
            out.push(StillUpdate::Clear {
                stamp: self.anchor,
                width,
                height,
                rects: Vec::new(),
            });
        }
    }

    /// Repainting equal pixels must not hide a refresh we still owe.
    #[cfg(target_os = "linux")]
    pub(crate) fn settled_at(&self, width: i32, height: i32) -> bool {
        (self.width, self.height) == (width, height)
            && self.in_flight.is_none()
            && self.retry_since.is_none()
            && !self.dirty.contains(&true)
            && self.covered.iter().all(|&block| block == Coverage::Current)
    }

    /// Whether a refresh is due at `now` and waits for a frame's pixels.
    pub fn wants_pixels(&self, now: Instant) -> bool {
        self.in_flight.is_none()
            && now.duration_since(self.last_change) >= STILL_AFTER
            && self
                .last_refresh
                .is_none_or(|at| now.duration_since(at) >= REFRESH_EVERY)
            && (self.replay || self.dirty.contains(&true))
    }

    /// Start over at `width` x `height`: every block dirty, none covered, the refresh in flight
    /// abandoned.
    fn restart(&mut self, width: i32, height: i32) {
        self.anchor = self.stamp;
        self.width = width.max(0);
        self.height = height.max(0);
        self.cols = in_blocks(self.width) as usize;
        let n = self.cols * in_blocks(self.height) as usize;
        self.dirty = vec![true; n];
        self.covered = vec![Coverage::Missing; n];
        self.changed_at = vec![self.stamp; n];
        self.replay = false;
        self.abandon();
    }

    /// Give the refresh in flight up: it finishes for no one. Its tiles are the caller's to restore.
    fn abandon(&mut self) -> Option<InFlight> {
        self.pending = None;
        self.retry_since = None;
        let job = self.in_flight.take()?;
        job.cancel.store(true, Ordering::Relaxed);
        Some(job)
    }

    /// Return the ordinary tiles to the next read, keeping any more recent damage.
    fn restore(&mut self, job: InFlight) {
        for tile in job.tiles {
            self.blocks(tile).for_each(|i| self.dirty[i] = true);
        }
    }

    /// The indices of the blocks `rect` reaches.
    fn blocks(&self, rect: Rectangle<i32, Physical>) -> impl Iterator<Item = usize> + use<> {
        let x0 = rect.loc.x.max(0) / BLOCK;
        let y0 = rect.loc.y.max(0) / BLOCK;
        let x1 = in_blocks((rect.loc.x + rect.size.w).min(self.width));
        let y1 = in_blocks((rect.loc.y + rect.size.h).min(self.height));
        let cols = self.cols;
        (y0..y1).flat_map(move |y| (x0..x1).map(move |x| y as usize * cols + x as usize))
    }

    /// The marked blocks as rectangles, one per run along a row of blocks, in frame pixels.
    fn runs(&self, marked: &[bool]) -> Vec<[u16; 4]> {
        let mut rects = Vec::new();
        for (row, line) in marked.chunks(self.cols.max(1)).enumerate() {
            let mut x = 0;
            while x < line.len() {
                if !line[x] {
                    x += 1;
                    continue;
                }
                let start = x;
                while x < line.len() && line[x] {
                    x += 1;
                }
                let r = self.clip(start as i32 * BLOCK, row as i32 * BLOCK, (x - start) as i32);
                rects.push([wire(r.loc.x), wire(r.loc.y), wire(r.size.w), wire(r.size.h)]);
            }
        }
        rects
    }

    /// The rectangle of `blocks` blocks from `(x, y)` along a row of blocks, within the frame.
    fn clip(&self, x: i32, y: i32, blocks: i32) -> Rectangle<i32, Physical> {
        let w = (blocks * BLOCK).min(self.width - x);
        let h = BLOCK.min(self.height - y);
        Rectangle::new((x, y).into(), (w, h).into())
    }

    /// Hand over a finished refresh's tiles that no damage reached since, covering their
    /// blocks, the last of them saying it ends the refresh; the blocks of the others are dirty
    /// again. Planning clears each dirty bit and only one refresh can be in flight, so a
    /// dirty block changed after the read, even when the frame counter wrapped.
    fn collect(&mut self, w: u16, h: u16, out: &mut Vec<StillUpdate>) {
        let Some(done) = self
            .ready
            .take()
            .or_else(|| self.worker.as_ref().and_then(|(_, rx)| rx.try_recv().ok()))
        else {
            return;
        };
        // A refresh a restart abandoned finishes for no one.
        if self
            .in_flight
            .as_ref()
            .is_none_or(|job| job.stamp != done.stamp)
        {
            return;
        }
        let Some(job) = self.in_flight.take() else {
            return;
        };
        if (done.tiles.is_none() || done.rejected.is_some()) && job.cancel.load(Ordering::Relaxed) {
            self.retry_since.get_or_insert(job.stamp);
            self.restore(job);
            return;
        }
        self.replay = false;
        self.retry_since = None;
        if let Some(tiles) = done.rejected {
            self.pending = Some(Pending {
                stamp: done.stamp,
                tiles,
            });
        }
        let Some(tiles) = done.tiles else {
            return;
        };
        let sent: usize = tiles.iter().map(|(_, png)| png.len()).sum();
        let before = out.len();
        self.publish((w, h), done.stamp, tiles, Coverage::Current, out);
        if out.len() > before && done.stamp != self.stamp {
            let saved = self.unchanged(self.max_bytes.saturating_sub(sent));
            self.publish((w, h), self.stamp, saved, Coverage::Previous, out);
        }
    }

    /// The kept tiles that hold what the screen shows now, within `left` bytes. Planning another
    /// read clears a dirty bit, so what counts is damage since theirs, across zero too.
    fn unchanged(&mut self, mut left: usize) -> Encoded {
        let Some(Pending { stamp, mut tiles }) = self.pending.take() else {
            return Vec::new();
        };
        let age = self.stamp.wrapping_sub(stamp);
        tiles.retain(|(rect, png)| {
            let room = left.checked_sub(png.len());
            let mut blocks = self.blocks(*rect);
            let still = blocks
                .all(|i| !self.dirty[i] && self.stamp.wrapping_sub(self.changed_at[i]) >= age);
            left = room.filter(|_| still).unwrap_or(left);
            still && room.is_some()
        });
        tiles.sort_unstable_by_key(|(r, _)| (r.loc.y, r.loc.x));
        tiles
    }

    /// Hand over the `tiles` nothing changed since, as one group, their blocks `held` at least.
    fn publish(
        &mut self,
        (width, height): (u16, u16),
        stamp: u32,
        tiles: Encoded,
        held: Coverage,
        out: &mut Vec<StillUpdate>,
    ) {
        for (rect, png) in tiles {
            let blocks: Vec<usize> = self.blocks(rect).collect();
            if blocks.iter().any(|&i| self.dirty[i]) {
                blocks.iter().for_each(|&i| self.dirty[i] = true);
                continue;
            }
            blocks
                .iter()
                .for_each(|&i| self.covered[i] = self.covered[i].max(held));
            out.push(StillUpdate::Tile {
                stamp,
                width,
                height,
                rect: [
                    wire(rect.loc.x),
                    wire(rect.loc.y),
                    wire(rect.size.w),
                    wire(rect.size.h),
                ],
                png,
                more: true,
            });
        }
        if let Some(StillUpdate::Tile { more, .. }) = out.last_mut() {
            *more = false;
        }
    }

    /// Start the refresh due at `now`, if one is, of a frame the GPU holds, the last one given to
    /// [`frame`](Self::frame): what its renderer reads for it, as RGBA.
    pub fn read_back(&mut self, now: Instant) -> Option<StillRead> {
        if !self.wants_pixels(now) {
            return None;
        }
        let (rect, tiles) = self.plan(self.replay)?;
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        self.start(
            Job {
                stamp: self.stamp,
                tiles,
                rect,
                pixels: Vec::new(),
                stride: rect.size.w as usize * 4,
                rgba: true,
                cancel: cancel.clone(),
            },
            Some(rx),
            now,
        );
        Some(StillRead {
            rect,
            rows: 0,
            bands: tx,
            cancel,
        })
    }

    /// Plan the whole picture without disturbing the damage, or take the
    /// tiles holding dirty blocks and mark those blocks clean for the read.
    fn plan(&mut self, whole: bool) -> Option<Plan> {
        let rect = if whole {
            Rectangle::new((0, 0).into(), (self.width, self.height).into())
        } else {
            self.bounds((0..self.dirty.len()).filter(|&i| self.dirty[i]))?
        };
        // Rows of whole blocks, and a picture wider than a tile of one block row cut across.
        let rows = ((TILE_PIXELS / rect.size.w.max(1) / BLOCK).max(1) * BLOCK)
            .min(in_blocks(rect.size.h) * BLOCK);
        let cols = (TILE_PIXELS / rows / BLOCK).max(1) * BLOCK;
        let mut tiles = Vec::new();
        for y in (rect.loc.y..rect.loc.y + rect.size.h).step_by(rows as usize) {
            for x in (rect.loc.x..rect.loc.x + rect.size.w).step_by(cols as usize) {
                let tile = Rectangle::new(
                    (x, y).into(),
                    (
                        cols.min(rect.loc.x + rect.size.w - x),
                        rows.min(rect.loc.y + rect.size.h - y),
                    )
                        .into(),
                );
                if !whole {
                    if !self.blocks(tile).any(|i| self.dirty[i]) {
                        continue;
                    }
                    self.blocks(tile).for_each(|i| self.dirty[i] = false);
                }
                tiles.push(tile);
            }
        }
        Some((rect, tiles))
    }

    /// Read the rectangle a refresh takes out of `pixels` and hand it to the encode thread.
    fn refresh(&mut self, pixels: StillPixels<'_>, now: Instant) {
        let Some((rect, tiles)) = self.plan(self.replay) else {
            return;
        };
        let stride = rect.size.w as usize * 4;
        let mut copy = Vec::with_capacity(stride * rect.size.h as usize);
        for row in rect.loc.y..rect.loc.y + rect.size.h {
            let at = row as usize * pixels.stride + rect.loc.x as usize * 4;
            let Some(line) = pixels.data.get(at..at + stride) else {
                self.replay = false;
                return;
            };
            copy.extend_from_slice(line);
        }
        self.start(
            Job {
                stamp: self.stamp,
                tiles,
                rect,
                pixels: copy,
                stride,
                rgba: pixels.rgba,
                cancel: Arc::new(AtomicBool::new(false)),
            },
            None,
            now,
        );
    }

    /// Hand `job` to the encode thread as the refresh in flight, its pixels in `bands` where the
    /// GPU holds them.
    fn start(&mut self, job: Job, bands: Option<mpsc::Receiver<GpuReadback>>, now: Instant) {
        let damage = if self.replay { self.plan(false) } else { None };
        let tiles = if self.replay {
            damage
                .as_ref()
                .map_or_else(Vec::new, |(_, tiles)| tiles.clone())
        } else {
            job.tiles.clone()
        };
        let change = self.retry_since.and_then(|since| {
            let age = job.stamp.wrapping_sub(since);
            let blocks = tiles.iter().flat_map(|&tile| self.blocks(tile));
            self.bounds(blocks.filter(|&i| job.stamp.wrapping_sub(self.changed_at[i]) < age))
                .filter(|r| i64::from(r.size.w) * i64::from(r.size.h) <= i64::from(TILE_PIXELS))
        });
        let in_flight = InFlight {
            stamp: job.stamp,
            tiles,
            cancel: job.cancel.clone(),
        };
        let (tx, _) = self
            .worker
            .get_or_insert_with(|| spawn_worker(self.max_bytes));
        if tx
            .send(Asked {
                job,
                bands,
                damage,
                change,
            })
            .is_ok()
        {
            self.in_flight = Some(in_flight);
            self.last_refresh = Some(now);
        } else {
            self.replay = false;
        }
    }

    /// The bounding rectangle of the given blocks, within the frame.
    fn bounds(&self, blocks: impl Iterator<Item = usize>) -> Option<Rectangle<i32, Physical>> {
        let cols = self.cols.max(1);
        let (mut x0, mut y0, mut x1, mut y1) = (usize::MAX, usize::MAX, 0, 0);
        for i in blocks {
            let (x, y) = (i % cols, i / cols);
            x0 = x0.min(x);
            y0 = y0.min(y);
            x1 = x1.max(x + 1);
            y1 = y1.max(y + 1);
        }
        (x0 != usize::MAX).then(|| {
            let (x, y) = (x0 as i32 * BLOCK, y0 as i32 * BLOCK);
            let w = (x1 as i32 * BLOCK).min(self.width) - x;
            let h = (y1 as i32 * BLOCK).min(self.height) - y;
            Rectangle::new((x, y).into(), (w, h).into())
        })
    }

    /// Wait for the refresh in flight to finish, for the tests.
    #[cfg(test)]
    pub(crate) fn settle(&mut self) {
        if let Some((_, rx)) = &self.worker {
            self.ready = rx.recv_timeout(Duration::from_secs(10)).ok();
        }
    }
}

/// The blocks `pixels` (0 or more) span.
fn in_blocks(pixels: i32) -> i32 {
    (pixels.max(0) + BLOCK - 1) / BLOCK
}

/// A size or coordinate as the wire carries it.
fn wire(v: i32) -> u16 {
    v.clamp(0, i32::from(u16::MAX)) as u16
}

/// The thread refreshes are encoded on, their tiles in parallel; it ends with its capture.
fn spawn_worker(max_bytes: usize) -> (mpsc::Sender<Asked>, mpsc::Receiver<Done>) {
    let (job_tx, job_rx) = mpsc::channel::<Asked>();
    let (done_tx, done_rx) = mpsc::channel();
    let _ = std::thread::Builder::new()
        .name("pxf-still".into())
        .spawn(move || {
            while let Ok(Asked { mut job, bands, damage, change }) = job_rx.recv() {
                let read = bands.is_none_or(|bands| gather(&mut job, &bands));
                let start = Instant::now();
                let mut r = job.rect;
                let result = if read {
                    encode(&job, max_bytes)
                } else {
                    Err(Skip::Unavailable)
                };
                let (tiles, rejected) = match result {
                    Err(Skip::OverBudget(pngs)) => {
                        let (mut tiles, mut saved) = if let Some((rect, plan)) = damage {
                            r = rect;
                            job.tiles = plan;
                            damage_only(&job, pngs, max_bytes, change)
                        } else {
                            (None, candidates(pngs, &[], change))
                        };
                        if tiles.is_none()
                            && let Some(tile) = change
                        {
                            job.tiles.clear();
                            job.tiles.push(tile);
                            r = tile;
                            tiles = encode(&job, max_bytes).ok();
                        }
                        let mut kept = 0;
                        saved.retain(|(rect, png)| {
                            if tiles.is_some() && includes(&job.tiles, *rect) {
                                return false;
                            }
                            kept += png.len();
                            kept <= SAVED_BYTES
                        });
                        (tiles, Some(saved))
                    }
                    other => (other.ok(), None),
                };
                match &tiles {
                    Some(t) => crate::log::debug!(
                        "[Still] Refresh of {}x{} at {},{}: {} tiles, {} bytes, encoded in {:.1} ms.",
                        r.size.w,
                        r.size.h,
                        r.loc.x,
                        r.loc.y,
                        t.len(),
                        t.iter().map(|(_, png)| png.len()).sum::<usize>(),
                        start.elapsed().as_secs_f64() * 1e3
                    ),
                    None => crate::log::debug!(
                        "[Still] Refresh of {}x{} at {},{} left to the video: {}.",
                        r.size.w,
                        r.size.h,
                        r.loc.x,
                        r.loc.y,
                        if job.cancel.load(Ordering::Relaxed) {
                            "the picture changed under it"
                        } else if rejected.is_some() {
                            "past its bound"
                        } else {
                            "could not read or encode it"
                        }
                    ),
                }
                if done_tx
                    .send(Done {
                        stamp: job.stamp,
                        tiles,
                        rejected,
                    })
                    .is_err()
                {
                    break;
                }
            }
        });
    (job_tx, done_rx)
}

/// Copy a job's pixels out of the GPU's buffers, as each of the `bands` they come in lands.
/// False where the rest never comes, the refresh canceled if one failed.
fn gather(job: &mut Job, bands: &mpsc::Receiver<GpuReadback>) -> bool {
    let whole = job.stride * job.rect.size.h as usize;
    job.pixels.reserve_exact(whole);
    while job.pixels.len() < whole {
        let Ok(band) = bands.recv() else {
            return false;
        };
        let deadline = Instant::now() + READBACK_TIMEOUT;
        if let Err(e) = band.read(deadline, |rows| job.pixels.extend_from_slice(rows)) {
            crate::log::debug!("[Still] {e}.");
            job.cancel.store(true, Ordering::Relaxed);
            return false;
        }
    }
    true
}

/// True if every RGB triple on the row has equal channels, in either RGBX or BGRX.
/// For each pair of pixels, compare adjacent bytes inside the first three channels.
/// The mask keeps only R/G and G/B differences in each pixel, ignoring padding and pixel boundaries.
fn gray_row(row: &[u8]) -> bool {
    let (blocks, tail) = row.as_chunks::<1024>();
    for block in blocks {
        let diff = block.as_chunks::<8>().0.iter().fold(0u64, |acc, p| {
            let x = u64::from_le_bytes(*p);
            acc | (x ^ (x >> 8))
        });
        if diff & 0x0000_ffff_0000_ffff != 0 {
            return false;
        }
    }
    let (pixels, remainder) = tail.as_chunks::<4>();
    remainder.is_empty() && pixels.iter().all(|p| p[0] == p[1] && p[1] == p[2])
}

/// Each index names an explicit RGB triple. Some canvas decoders change the levels of
/// grayscale PNGs when drawing large tiles, even with an sRGB chunk.
static GRAY_PALETTE: [u8; 256 * 3] = {
    let mut palette = [0; 256 * 3];
    let mut i = 0;
    while i < palette.len() {
        palette[i] = (i / 3) as u8;
        i += 1;
    }
    palette
};

/// A full PLTE chunk costs the RGB triples, its length, its tag and its CRC.
/// Skip the gray check when dropping two channels cannot recover those bytes before compression.
const PALETTE_BYTES: usize = GRAY_PALETTE.len() + 12;

/// Use the same filter and compression for palette indices and RGB triples.
fn tile_png(w: usize, h: usize, data: &[u8], palette: Option<&[u8]>) -> Option<Vec<u8>> {
    let mut png = Vec::new();
    let mut encoder = png::Encoder::new(&mut png, w as u32, h as u32);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_compression(png::Compression::Fast);
    encoder.set_filter(png::Filter::Adaptive);
    if let Some(colors) = palette {
        encoder.set_color(png::ColorType::Indexed);
        encoder.set_palette(colors);
    } else {
        encoder.set_color(png::ColorType::Rgb);
    }
    let mut writer = encoder.write_header().ok()?;
    writer.write_image_data(data).ok()?;
    writer.finish().ok()?;
    Some(png)
}

/// Why a refresh produced no tiles.
#[derive(Debug)]
enum Skip {
    Unavailable,
    OverBudget(Encoded),
}

/// A job's tiles as PNGs, subject to the combined limit on the final files.
fn encode(job: &Job, max_bytes: usize) -> Result<Encoded, Skip> {
    let tiles = compress(job, |_| true)?;
    if size(&tiles) > max_bytes {
        return Err(Skip::OverBudget(tiles));
    }
    Ok(tiles)
}

/// The bytes of all `tiles` together.
fn size(tiles: &Encoded) -> usize {
    tiles.iter().map(|(_, png)| png.len()).sum()
}

/// The damage alone after the whole picture's `pngs` were too large, and candidates to save.
/// Both plans are in scan order. Reuse the PNGs if every requested tile
/// has an exact match. Otherwise, encode that plan from the same read, which can stop early:
/// nothing takes what it leaves. A shorter last strip can leave full strips in both plans.
/// The worker drops their duplicates only once it knows which plan succeeded.
fn damage_only(
    job: &Job,
    pngs: Encoded,
    max_bytes: usize,
    change: Option<Rectangle<i32, Physical>>,
) -> (Option<Encoded>, Encoded) {
    let mut next = job.tiles.iter().peekable();
    let (mut same, rest): (Encoded, Encoded) = pngs
        .into_iter()
        .partition(|(rect, _)| next.next_if_eq(&rect).is_some());
    let coincide = next.peek().is_none();
    if coincide && size(&same) <= max_bytes {
        return (Some(same), keep(rest));
    }
    same.extend(rest);
    if coincide {
        return (None, candidates(same, &[], change));
    }
    let saved = candidates(same, &job.tiles, change);
    let bytes = AtomicUsize::new(0);
    let retry = compress(job, |n| {
        bytes.fetch_add(n, Ordering::Relaxed) + n <= max_bytes
    });
    (retry.ok(), saved)
}

/// When a full palette accounts for at least half the indexed file, also encode RGB
/// and keep the smaller file. This covers sparse tiles even on a large desktop.
fn compress(job: &Job, keep: impl Fn(usize) -> bool + Sync) -> Result<Encoded, Skip> {
    let tiles: Option<Vec<_>> = job
        .tiles
        .par_iter()
        .map(|tile| {
            if job.cancel.load(Ordering::Relaxed) {
                return None;
            }
            let w = tile.size.w as usize;
            let h = tile.size.h as usize;
            let x = (tile.loc.x - job.rect.loc.x) as usize * 4;
            let y = (tile.loc.y - job.rect.loc.y) as usize;
            let rows = (y..y + h).map(|row| {
                let at = row * job.stride + x;
                &job.pixels[at..at + 4 * w]
            });
            let indexed = if w * h * 2 > PALETTE_BYTES && rows.clone().all(gray_row) {
                let mut gray = Vec::with_capacity(w * h);
                for row in rows.clone() {
                    gray.extend(row.as_chunks::<4>().0.iter().map(|p| p[1]));
                }
                let level = gray[0];
                if gray.iter().all(|&g| g == level) {
                    let at = usize::from(level) * 3;
                    gray.fill(0);
                    let png = tile_png(w, h, &gray, Some(&GRAY_PALETTE[at..at + 3]))?;
                    return Some((*tile, png));
                }
                let png = tile_png(w, h, &gray, Some(&GRAY_PALETTE))?;
                if png.len() > PALETTE_BYTES * 2 {
                    return Some((*tile, png));
                }
                Some(png)
            } else {
                None
            };
            let mut rgb = Vec::with_capacity(w * h * 3);
            let (r, b) = if job.rgba { (0, 2) } else { (2, 0) };
            for row in rows {
                for px in row.as_chunks::<4>().0 {
                    rgb.extend_from_slice(&[px[r], px[1], px[b]]);
                }
            }
            let rgb = tile_png(w, h, &rgb, None)?;
            let png = indexed.filter(|p| p.len() < rgb.len()).unwrap_or(rgb);
            Some((*tile, png))
        })
        .map(|tile| tile.filter(|(_, png)| keep(png.len())))
        .collect();
    tiles
        .filter(|_| !job.cancel.load(Ordering::Relaxed))
        .ok_or(Skip::Unavailable)
}

#[cfg(test)]
mod tests {
    use super::*;

    const W: i32 = 200;
    const H: i32 = 120;

    /// A `W` x `H` BGRA frame whose pixel at `(x, y)` reads `seed` in its own colors.
    fn picture(seed: u8) -> Vec<u8> {
        picture_of(W, H, seed)
    }

    fn picture_of(w: i32, h: i32, seed: u8) -> Vec<u8> {
        let mut px = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            for x in 0..w {
                px.extend_from_slice(&[(x as u8) ^ seed, (y as u8).wrapping_mul(3), seed, 0]);
            }
        }
        px
    }

    fn pixels(data: &[u8]) -> Option<StillPixels<'_>> {
        pixels_of(data, W)
    }

    fn pixels_of(data: &[u8], w: i32) -> Option<StillPixels<'_>> {
        Some(StillPixels {
            data,
            stride: (w * 4) as usize,
            rgba: false,
        })
    }

    fn rect(x: i32, y: i32, w: i32, h: i32) -> Rectangle<i32, Physical> {
        Rectangle::new((x, y).into(), (w, h).into())
    }

    /// The tiles among `updates`, each checked pixel for pixel against the BGRA `frame`.
    fn tiles(updates: &[StillUpdate], frame: &[u8]) -> Vec<[u16; 4]> {
        tiles_of(updates, frame, W)
    }

    fn tiles_of(updates: &[StillUpdate], frame: &[u8], w: i32) -> Vec<[u16; 4]> {
        updates
            .iter()
            .filter_map(|u| match u {
                StillUpdate::Tile { rect, png, .. } => {
                    let img = image::load_from_memory(png).unwrap().to_rgb8();
                    let [x, y, tw, th] = rect.map(u32::from);
                    assert_eq!(img.dimensions(), (tw, th));
                    for (tx, ty, p) in img.enumerate_pixels() {
                        let at = (((y + ty) * w as u32 + x + tx) * 4) as usize;
                        assert_eq!(
                            p.0,
                            [frame[at + 2], frame[at + 1], frame[at]],
                            "pixel {tx},{ty} of {rect:?}"
                        );
                    }
                    Some(*rect)
                }
                _ => None,
            })
            .collect()
    }

    /// The area the tiles among `updates` cover.
    fn area(rects: &[[u16; 4]]) -> u32 {
        rects
            .iter()
            .map(|r| u32::from(r[2]) * u32::from(r[3]))
            .sum()
    }

    #[test]
    fn gray_checks_every_color_byte_and_ignores_only_the_fourth() {
        let mut row = vec![0; 537 * 4];
        for (i, p) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            p[..3].fill(i as u8);
            p[3] = !i as u8;
        }
        assert!(gray_row(&row));
        for n in 0..row.len() {
            row[n] ^= 1;
            assert_eq!(gray_row(&row), n % 4 == 3, "byte {n}");
            row[n] ^= 1;
        }
        assert!(!gray_row(&row[..row.len() - 1]));
    }

    #[test]
    fn a_gray_tile_can_border_a_color_tile_on_padded_rows() {
        for rgba in [true, false] {
            let stride = 541 * 4 + 3;
            let mut pixels = vec![0; stride * 5];
            for y in 0..5 {
                for x in 0..541 {
                    let i = y * stride + x * 4;
                    pixels[i..i + 3].fill(((x * x + 17 * x * y) >> 3) as u8);
                    pixels[i + 3] = x as u8;
                }
                let pad = (y + 1) * stride - 3;
                pixels[pad..pad + 3].copy_from_slice(&[1, 2, 3]);
            }
            let i = stride * 4 + 540 * 4;
            pixels[i..i + 3].copy_from_slice(&[7, 19, 89]);
            let job = Job {
                stamp: 1,
                rect: rect(10, 20, 541, 5),
                tiles: vec![rect(11, 21, 257, 4), rect(268, 21, 283, 4)],
                pixels,
                stride,
                rgba,
                cancel: Arc::new(AtomicBool::new(false)),
            };
            let encoded = encode(&job, 4 << 20).unwrap();
            assert_eq!(encoded.len(), 2);
            for (n, (r, png)) in encoded.iter().enumerate() {
                assert_eq!(png[24], 8);
                assert_eq!(png[25], if n == 0 { 3 } else { 2 });
                let decoded = image::load_from_memory(png).unwrap().to_rgba8();
                assert_eq!(decoded.dimensions(), (r.size.w as u32, r.size.h as u32));
                for (x, y, px) in decoded.enumerate_pixels() {
                    let at = ((r.loc.y - 20) as usize + y as usize) * stride
                        + ((r.loc.x - 10) as usize + x as usize) * 4;
                    let p = &job.pixels[at..at + 4];
                    let expected = if rgba {
                        [p[0], p[1], p[2], 255]
                    } else {
                        [p[2], p[1], p[0], 255]
                    };
                    assert_eq!(px.0, expected);
                }
            }
            let bytes = encoded.iter().map(|(_, png)| png.len()).sum::<usize>();
            assert!(encode(&job, bytes).is_ok());
            assert!(matches!(encode(&job, bytes - 1), Err(Skip::OverBudget(_))));
            job.cancel.store(true, Ordering::Relaxed);
            assert!(matches!(encode(&job, bytes), Err(Skip::Unavailable)));
        }
    }

    #[test]
    fn indexed_and_rgb_ramps_decode_to_the_same_256_levels() {
        let gray: Vec<u8> = (0..=255).cycle().take(3840 * 16).collect();
        let rgb: Vec<u8> = gray.iter().flat_map(|&v| [v; 3]).collect();
        let indexed = tile_png(3840, 16, &gray, Some(&GRAY_PALETTE)).unwrap();
        let color = tile_png(3840, 16, &rgb, None).unwrap();
        assert_eq!(indexed[25], 3);
        assert_eq!(color[25], 2);
        let decode = |png: &[u8]| image::load_from_memory(png).unwrap().to_rgb8().into_raw();
        assert_eq!(decode(&indexed), rgb);
        assert_eq!(decode(&color), rgb);
    }

    #[test]
    fn small_gray_tiles_use_rgb_and_solid_tiles_need_one_palette_entry() {
        for level in [0, 128, 255] {
            let job = Job {
                stamp: 1,
                rect: rect(0, 0, 48, 16),
                tiles: vec![rect(0, 0, 16, 16), rect(16, 0, 32, 16)],
                pixels: vec![level; 48 * 16 * 4],
                stride: 48 * 4,
                rgba: true,
                cancel: Arc::new(AtomicBool::new(false)),
            };
            let encoded = encode(&job, 4 << 20).unwrap();
            assert_eq!(encoded[0].1[25], 2);
            let png = &encoded[1].1;
            assert_eq!(png[25], 3);
            assert_eq!(&png[33..41], b"\x00\x00\x00\x03PLTE");
            for (_, bytes) in encoded {
                let rgb = image::load_from_memory(&bytes).unwrap().to_rgb8();
                assert!(rgb.as_raw().iter().all(|&v| v == level));
            }
        }
    }

    #[test]
    fn a_sparse_gray_tile_keeps_the_smaller_rgb_file() {
        let mut pixels = vec![0; 1024 * 4];
        pixels[..3].fill(255);
        let job = Job {
            stamp: 1,
            rect: rect(0, 0, 64, 16),
            tiles: vec![rect(0, 0, 64, 16)],
            pixels,
            stride: 64 * 4,
            rgba: true,
            cancel: Arc::new(AtomicBool::new(false)),
        };
        let encoded = encode(&job, PALETTE_BYTES).unwrap();
        assert_eq!(encoded[0].1[25], 2);
        assert!(matches!(
            encode(&job, encoded[0].1.len() - 1),
            Err(Skip::OverBudget(_))
        ));
    }

    #[test]
    fn a_still_screen_is_sent_whole_once_then_only_what_changed() {
        let mut still = StillRefresh::default();
        let t = Instant::now();
        let a = picture(1);
        let first = still.frame(W, H, None, pixels(&a), false, t);
        assert!(matches!(
            first[0],
            StillUpdate::Reset {
                width: 200,
                height: 120,
                ..
            }
        ));
        assert!(
            still
                .frame(W, H, Some(&[]), pixels(&a), false, t + STILL_AFTER / 2)
                .is_empty()
        );
        assert!(
            still
                .frame(W, H, Some(&[]), pixels(&a), false, t + STILL_AFTER)
                .is_empty()
        );
        still.settle();
        let whole = still.frame(W, H, Some(&[]), pixels(&a), false, t + STILL_AFTER);
        assert_eq!(area(&tiles(&whole, &a)), (W * H) as u32);

        // A change clears the blocks it reaches and, once still again, is all that is sent.
        let mut b = a.clone();
        for x in 50..60 {
            b[((70 * W + x) * 4) as usize] ^= 0xff;
        }
        let t = t + Duration::from_secs(1);
        let moved = still.frame(W, H, Some(&[rect(50, 70, 10, 1)]), pixels(&b), false, t);
        assert!(
            matches!(&moved[..], [StillUpdate::Clear { width: 200, height: 120, rects, .. }] if rects == &[[48, 64, 16, 16]]),
            "{moved:?}"
        );
        assert!(
            still
                .frame(W, H, Some(&[]), pixels(&b), false, t + STILL_AFTER)
                .is_empty()
        );
        still.settle();
        let again = still.frame(W, H, Some(&[]), pixels(&b), false, t + STILL_AFTER);
        assert_eq!(tiles(&again, &b), vec![[48, 64, 16, 16]]);
        // Nothing dirty is left to send.
        let later = t + STILL_AFTER + REFRESH_EVERY * 2;
        assert!(
            still
                .frame(W, H, Some(&[]), pixels(&b), false, later)
                .is_empty()
        );
        assert!(still.in_flight.is_none());
    }

    #[test]
    fn a_tile_damage_reached_after_its_frame_is_held_back_and_sent_again() {
        let (w, h) = (1024, 256);
        let mut still = StillRefresh::default();
        let t = Instant::now();
        let a = picture_of(w, h, 2);
        still.frame(w, h, None, pixels_of(&a, w), false, t);
        still.frame(w, h, Some(&[]), pixels_of(&a, w), false, t + STILL_AFTER);
        still.settle();
        // The tile the damage reaches is dropped; nothing covered it, so nothing is cleared.
        let b = picture_of(w, h, 3);
        let t = t + STILL_AFTER;
        let mid = still.frame(w, h, Some(&[rect(0, 0, 4, 4)]), pixels_of(&b, w), false, t);
        let sent = tiles_of(&mid, &a, w);
        assert!(
            !sent.is_empty() && sent.iter().all(|r| r[1] >= 16),
            "{sent:?}"
        );
        assert!(!mid.iter().any(|u| matches!(u, StillUpdate::Clear { .. })));
        assert!(area(&sent) < (w * h) as u32);
        // Once still, the dropped tile goes, read from the new frame.
        let t = t + STILL_AFTER + REFRESH_EVERY;
        still.frame(w, h, Some(&[]), pixels_of(&b, w), false, t);
        still.settle();
        let rest = still.frame(w, h, Some(&[]), pixels_of(&b, w), false, t);
        let resent = tiles_of(&rest, &b, w);
        assert_eq!(area(&sent) + area(&resent), (w * h) as u32);
    }

    #[test]
    fn damage_after_the_frame_counter_wraps_keeps_an_old_tile_off_the_screen() {
        let mut still = StillRefresh {
            stamp: u32::MAX,
            ..StillRefresh::default()
        };
        still.restart(W, H);
        let t = Instant::now();
        let a = picture(1);
        still.refresh(pixels(&a).unwrap(), t + STILL_AFTER);
        still.settle();
        let t = t + STILL_AFTER;
        let change = [rect(0, 0, 1, 1)];
        assert!(still.frame(W, H, Some(&change), None, false, t).is_empty());
        let mut b = a;
        b[0] ^= 1;
        let t = t + REFRESH_EVERY;
        still.frame(W, H, Some(&[]), pixels(&b), false, t);
        still.settle();
        let updates = still.frame(W, H, Some(&[]), None, false, t);
        assert_eq!(area(&tiles(&updates, &b)), (W * H) as u32);
    }

    #[test]
    fn a_tile_read_after_the_counter_wraps_can_cover_unchanged_blocks() {
        let mut still = StillRefresh {
            stamp: u32::MAX,
            ..StillRefresh::default()
        };
        still.restart(W, H);
        let a = picture(1);
        let t = Instant::now() + STILL_AFTER;
        still.frame(W, H, Some(&[]), pixels(&a), false, t);
        still.settle();
        let updates = still.frame(W, H, Some(&[]), None, false, t);
        assert_eq!(area(&tiles(&updates, &a)), (W * H) as u32);
    }

    #[test]
    fn a_refresh_damage_reaches_while_it_encodes_is_read_again_whole() {
        let (w, h) = (3840, 2160);
        let mut still = StillRefresh::default();
        let t = Instant::now();
        let a = picture_of(w, h, 7);
        still.frame(w, h, None, pixels_of(&a, w), false, t);
        still.frame(w, h, Some(&[]), pixels_of(&a, w), false, t + STILL_AFTER);
        let first = still.frame(
            w,
            h,
            Some(&[rect(0, 0, 4, 4)]),
            pixels_of(&a, w),
            false,
            t + STILL_AFTER,
        );
        still.settle();
        let first = [
            first,
            still.frame(w, h, Some(&[]), pixels_of(&a, w), false, t + STILL_AFTER),
        ]
        .concat();
        let t = t + Duration::from_secs(2);
        still.frame(w, h, Some(&[]), pixels_of(&a, w), false, t);
        still.settle();
        let second = still.frame(w, h, Some(&[]), pixels_of(&a, w), false, t);
        assert_eq!(
            area(&tiles_of(&first, &a, w)) + area(&tiles_of(&second, &a, w)),
            (w * h) as u32
        );
    }

    #[test]
    fn a_pause_can_cross_zero_and_several_quarter_turns() {
        let mut still = StillRefresh {
            anchor: u32::MAX,
            stamp: 8,
            ..StillRefresh::default()
        };
        let mut out = Vec::new();
        let step = 1 << 30;
        still.advance(9, 64, 16, &mut out);
        assert_eq!(out.len(), 4);
        for (i, update) in out.iter().enumerate() {
            let at = u32::MAX.wrapping_add((i as u32 + 1).wrapping_mul(step));
            assert!(matches!(update, StillUpdate::Clear { stamp, rects, .. }
                if *stamp == at && rects.is_empty()));
        }
        assert_eq!(still.stamp.wrapping_sub(still.anchor), 9);
    }

    #[test]
    fn a_read_left_pending_for_half_a_turn_is_retried() {
        let t = Instant::now();
        let mut still = StillRefresh::default();
        let a = picture(1);
        still.frame(W, H, None, None, false, t);
        still.frame(W, H, Some(&[]), pixels(&a), false, t + STILL_AFTER);
        still.settle();
        let previous = still.stamp;
        still.stamp = previous.wrapping_add(1 << 31);
        let mut updates = Vec::new();
        still.advance(previous, W as u16, H as u16, &mut updates);
        still.collect(W as u16, H as u16, &mut updates);
        assert!(matches!(
            &updates[..],
            [StillUpdate::Clear { .. }, StillUpdate::Clear { .. }]
        ));
        assert!(still.wants_pixels(t + STILL_AFTER + REFRESH_EVERY));
    }

    #[test]
    fn a_request_sends_every_tile_again_and_a_resize_starts_over() {
        let mut still = StillRefresh::default();
        let t = Instant::now();
        let a = picture(4);
        still.frame(W, H, None, pixels(&a), false, t);
        still.frame(W, H, Some(&[]), pixels(&a), false, t + STILL_AFTER);
        still.settle();
        still.frame(W, H, Some(&[]), pixels(&a), false, t + STILL_AFTER);
        let before = still.stamp;
        let restarted = still.frame(W, H, Some(&[]), pixels(&a), true, t + STILL_AFTER * 2);
        assert!(
            matches!(restarted[..], [StillUpdate::Restart { stamp, .. }] if stamp > before),
            "{restarted:?}"
        );
        // What consumers held before the request is still cleared where it changes.
        let moved = still.frame(
            W,
            H,
            Some(&[rect(50, 70, 10, 1)]),
            pixels(&a),
            false,
            t + STILL_AFTER * 2,
        );
        assert!(
            matches!(&moved[..], [StillUpdate::Clear { rects, .. }] if rects == &[[48, 64, 16, 16]]),
            "{moved:?}"
        );
        let later = t + Duration::from_secs(1);
        still.frame(W, H, Some(&[]), pixels(&a), false, later);
        still.settle();
        let whole = still.frame(W, H, Some(&[]), pixels(&a), false, later);
        assert_eq!(area(&tiles(&whole, &a)), (W * H) as u32);
        still.frame(W, H, Some(&[]), pixels(&a), true, later);
        // A refresh in flight across a restart is never handed over.
        let t = t + Duration::from_secs(2);
        still.frame(W, H, Some(&[]), pixels(&a), false, t);
        still.settle();
        let resized = still.frame(W - 8, H, Some(&[]), None, false, t);
        assert!(
            matches!(
                &resized[..],
                [StillUpdate::Reset {
                    width: 192,
                    height: 120,
                    ..
                }]
            ),
            "{resized:?}"
        );
    }

    fn noise(w: i32, h: i32) -> Vec<u8> {
        let mut noise = vec![0u8; (w * h * 4) as usize];
        let mut x = 0x9e37_79b9u32;
        for b in &mut noise {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            *b = x as u8;
        }
        noise
    }

    /// Each change lands after the worker finishes but before its result is collected.
    fn retry_after_damage(changes: &[Rectangle<i32, Physical>]) -> (StillRefresh, Vec<[u16; 4]>) {
        let (w, h) = (768, 512);
        let mut frame = noise(w, h);
        let mut still = StillRefresh::with_max_mib(1);
        let t = Instant::now();
        still.frame(w, h, None, None, false, t);
        let mut t = t + STILL_AFTER;
        still.frame(w, h, Some(&[]), pixels_of(&frame, w), false, t);
        still.settle();
        for &change in changes {
            for y in change.loc.y..change.loc.y + change.size.h {
                let at = ((y * w + change.loc.x) * 4) as usize;
                frame[at..at + change.size.w as usize * 4].fill(0);
            }
            assert!(
                still
                    .frame(w, h, Some(&[change]), None, false, t)
                    .is_empty()
            );
            t += REFRESH_EVERY;
            still.frame(w, h, Some(&[]), pixels_of(&frame, w), false, t);
            still.settle();
        }
        let updates = still.frame(w, h, Some(&[]), None, false, t);
        assert!(!still.wants_pixels(t + REFRESH_EVERY));
        for (i, update) in updates.iter().enumerate() {
            assert!(
                matches!(update, StillUpdate::Tile { more, .. } if *more == (i + 1 < updates.len()))
            );
        }
        (still, tiles_of(&updates, &frame, w))
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_repaint_cannot_hide_a_rejection_or_a_partially_covered_retry() {
        let (missed, none) = retry_after_damage(&[]);
        assert!(none.is_empty());
        assert!(!missed.dirty.contains(&true));
        assert!(!missed.settled_at(768, 512));
        let (partial, one) = retry_after_damage(&[rect(51, 70, 1, 1)]);
        assert_eq!(one, [[48, 64, 16, 16]]);
        assert!(!partial.dirty.contains(&true));
        assert!(!partial.settled_at(768, 512));
        let (complete, all) = retry_after_damage(&[rect(0, 0, 768, 80)]);
        assert_eq!(area(&all), 768 * 512);
        assert!(complete.settled_at(768, 512));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_repaint_can_narrow_again_after_an_oversized_change_is_replaced() {
        let (w, h) = (768, 528);
        let flat = vec![0; (w * h * 4) as usize];
        let mut noisy = noise(w, h);
        noisy[(w * 512 * 4) as usize..].fill(0);
        let canvas = rect(0, 0, w, 512);
        let mut still = StillRefresh::with_max_mib(1);
        let mut t = Instant::now();
        let mut refresh = |s: &mut StillRefresh, frame: &[u8], change: &[_]| {
            s.frame(w, h, Some(change), None, false, t);
            t += REFRESH_EVERY + STILL_AFTER;
            s.frame(w, h, Some(&[]), pixels_of(frame, w), false, t);
            s.settle();
            let over = s.ready.as_ref().unwrap().rejected.is_some();
            let updates = s.frame(w, h, Some(&[]), None, false, t);
            (over, area(&tiles_of(&updates, frame, w)))
        };
        assert_eq!(refresh(&mut still, &flat, &[]), (false, 768 * 528));
        assert!(still.settled_at(w, h));
        // The last row of blocks stays covered throughout. No page joins.
        assert_eq!(refresh(&mut still, &noisy, &[canvas]), (true, 0));
        assert!(!still.settled_at(w, h));
        assert_eq!(refresh(&mut still, &flat, &[canvas]), (false, 768 * 512));
        assert!(still.settled_at(w, h));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_repaint_cannot_hide_a_restart_that_exceeds_the_budget() {
        // A follower has both halves. A joining page has neither.
        let (w, h) = (768, 512);
        let frame = noise(w, h);
        let half = rect(0, 0, w, h / 2);
        let mut first = frame.clone();
        first[frame.len() / 2..].fill(0);
        let mut still = StillRefresh::with_max_mib(1);
        let mut t = Instant::now();
        let mut refresh = |s: &mut StillRefresh, pixels: &[u8], change: &[_], restart| {
            let start = s.frame(w, h, Some(change), None, restart, t);
            t += REFRESH_EVERY + STILL_AFTER;
            s.frame(w, h, Some(&[]), pixels_of(pixels, w), false, t);
            s.settle();
            let done = s.ready.as_ref().unwrap();
            assert_eq!(done.rejected.is_some(), restart);
            let updates = s.frame(w, h, Some(&[]), None, false, t);
            let sent = area(&tiles_of(&updates, pixels, w));
            (start, sent)
        };
        assert_eq!(refresh(&mut still, &first, &[], false).1, (w * h) as u32);
        let bottom = rect(0, h / 2, w, h / 2);
        assert_eq!(
            refresh(&mut still, &frame, &[bottom], false).1,
            (w * h / 2) as u32
        );
        assert!(still.settled_at(w, h));

        let (start, sent) = refresh(&mut still, &frame, &[], true);
        assert!(matches!(start.as_slice(), [StillUpdate::Restart { .. }]));
        assert_eq!(sent, 0);
        // Keep the old page's coverage to issue clears. Do not elide the
        // top-half repaint, even when its pixels match the packed surface.
        assert!(!still.settled_at(w, h));
        let (clear, recovered) = refresh(&mut still, &frame, &[half], false);
        assert!(matches!(clear.as_slice(), [StillUpdate::Clear { .. }]));
        assert_eq!(recovered, (w * h / 2) as u32);
        assert!(!still.settled_at(w, h), "the bottom half is still missing");
        let (clear, recovered) = refresh(&mut still, &frame, &[bottom], false);
        assert!(matches!(clear.as_slice(), [StillUpdate::Clear { .. }]));
        assert_eq!(recovered, (w * h / 2) as u32);
        assert!(still.settled_at(w, h));
    }

    #[test]
    fn a_small_change_survives_a_retry_that_is_still_too_large() {
        let change = rect(51, 70, 1, 1);
        let (mut still, sent) = retry_after_damage(&[change]);
        assert_eq!(sent, [[48, 64, 16, 16]]);

        // A whole new refresh would exceed the budget and lose the only covered block.
        let t = Instant::now() + Duration::from_secs(5);
        still.anchor = still.stamp.wrapping_sub((1 << 30) - 1);
        let updates = still.frame(768, 512, Some(&[]), None, false, t);
        assert!(matches!(&updates[..], [StillUpdate::Clear { rects, .. }] if rects.is_empty()));
        assert!(!still.wants_pixels(t));
        let updates = still.frame(768, 512, Some(&[change]), None, false, t);
        assert!(matches!(&updates[..], [StillUpdate::Clear { rects, .. }] if *rects == sent));
    }

    #[test]
    fn a_retry_that_now_fits_covers_the_whole_picture() {
        assert_eq!(
            area(&retry_after_damage(&[rect(0, 0, 768, 80)]).1),
            768 * 512
        );
    }

    #[test]
    fn damage_before_the_small_tile_is_collected_retries_the_whole_picture() {
        let changes = [rect(51, 70, 1, 1), rect(0, 96, 768, 80)];
        assert_eq!(area(&retry_after_damage(&changes).1), 768 * 512);
    }

    #[test]
    fn a_restart_past_the_limit_keeps_the_change_without_another_draw() {
        let (w, h) = (768, 512);
        let frame = noise(w, h);
        let mut still = StillRefresh::with_max_mib(1);
        let mut t = Instant::now();
        still.frame(w, h, None, None, false, t);
        let tick = STILL_AFTER + REFRESH_EVERY;
        let finish = |still: &mut StillRefresh, t| {
            still.frame(w, h, Some(&[]), pixels_of(&frame, w), false, t);
            still.settle();
            let updates = still.frame(w, h, Some(&[]), None, false, t);
            for (i, update) in updates.iter().enumerate() {
                assert!(
                    matches!(update, StillUpdate::Tile { more, .. } if *more == (i + 1 < updates.len()))
                );
            }
            tiles_of(&updates, &frame, w)
        };
        t += tick;
        assert!(finish(&mut still, t).is_empty());
        // The next band fits alone. A restart during the quiet period would swallow it.
        still.frame(w, h, Some(&[rect(0, 0, w, h / 2)]), None, false, t);
        still.frame(w, h, Some(&[]), None, true, t);
        t += tick;
        let sent = finish(&mut still, t);
        assert_eq!(area(&sent), (w * h / 2) as u32);
        assert!(sent.iter().all(|r| r[1] + r[3] <= (h / 2) as u16));
        assert!(!still.wants_pixels(t + tick));

        // A single tile can use the pixels already read for the restart.
        let out = still.frame(w, h, Some(&[rect(51, 70, 1, 1)]), None, true, t);
        assert!(
            matches!(&out[..], [StillUpdate::Restart { .. }, StillUpdate::Clear { rects, .. }] if rects == &[[48, 64, 16, 16]])
        );
        t += tick;
        assert_eq!(finish(&mut still, t), [[48, 64, 16, 16]]);
        assert!(!still.wants_pixels(t + tick));
        still.frame(w, h, Some(&[]), None, true, t);
        t += tick;
        assert!(finish(&mut still, t).is_empty());
        assert!(!still.wants_pixels(t + tick));
    }

    #[test]
    fn repeated_restarts_keep_a_read_in_flight_and_later_damage() {
        let (w, h) = (768, 512);
        let mut frame = noise(w, h);
        let mut still = StillRefresh::with_max_mib(1);
        let mut t = Instant::now();
        let tick = STILL_AFTER + REFRESH_EVERY;
        still.frame(w, h, None, None, false, t);
        t += tick;
        still.frame(w, h, Some(&[]), pixels_of(&frame, w), false, t);
        still.settle();
        still.frame(w, h, Some(&[]), None, false, t);
        still.frame(w, h, Some(&[rect(0, 0, 1, 1)]), None, false, t);
        for _ in 0..2 {
            t += tick;
            still.frame(w, h, Some(&[]), pixels_of(&frame, w), false, t);
            still.settle();
            let out = still.frame(w, h, Some(&[]), None, true, t);
            assert!(matches!(out[..], [StillUpdate::Restart { .. }]));
        }
        t += tick;
        still.frame(w, h, Some(&[]), pixels_of(&frame, w), false, t);
        still.settle();
        // Another edit arrived after encoding but before the worker's result was taken.
        frame[16 * 4] ^= 0xff;
        let change = rect(16, 0, 1, 1);
        assert!(
            still
                .frame(w, h, Some(&[change]), None, false, t)
                .is_empty()
        );
        t += tick;
        still.frame(w, h, Some(&[]), pixels_of(&frame, w), false, t);
        still.settle();
        let updates = still.frame(w, h, Some(&[]), None, false, t);
        assert_eq!(tiles_of(&updates, &frame, w), [[0, 0, 32, 16]]);
        assert!(!still.wants_pixels(t + tick));
    }

    #[test]
    fn damage_during_a_restart_keeps_the_earlier_band_as_well() {
        let (w, h) = (768, 512);
        let mut frame = noise(w, h);
        let mut still = StillRefresh::with_max_mib(1);
        let mut t = Instant::now();
        let tick = STILL_AFTER + REFRESH_EVERY;
        still.frame(w, h, None, None, false, t);
        t += tick;
        still.frame(w, h, Some(&[]), pixels_of(&frame, w), false, t);
        still.settle();
        still.frame(w, h, Some(&[]), None, false, t);

        still.frame(w, h, Some(&[rect(0, 0, w, h / 2)]), None, true, t);
        t += tick;
        still.frame(w, h, Some(&[]), pixels_of(&frame, w), false, t);
        still.settle();
        frame[0] ^= 0xff;
        assert!(
            still
                .frame(w, h, Some(&[rect(0, 0, 1, 1)]), None, false, t)
                .is_empty()
        );

        t += tick;
        still.frame(w, h, Some(&[]), pixels_of(&frame, w), false, t);
        still.settle();
        let updates = still.frame(w, h, Some(&[]), None, false, t);
        let sent = tiles_of(&updates, &frame, w);
        assert_eq!(area(&sent), (w * h / 2) as u32);
        assert!(!still.wants_pixels(t + tick));
    }

    #[test]
    fn a_rejected_restart_does_not_swallow_the_next_two_edits() {
        let (w, h) = (1024, 768);
        let mut frame = noise(w, h);
        let mut still = StillRefresh::with_max_mib(1);
        let mut t = Instant::now();
        let finish = |still: &mut StillRefresh, t, frame: &[u8]| {
            still.frame(w, h, Some(&[]), pixels_of(frame, w), false, t);
            still.settle();
            tiles_of(&still.frame(w, h, Some(&[]), None, false, t), frame, w)
        };
        still.frame(w, h, None, None, false, t);
        t += REFRESH_EVERY;
        assert!(finish(&mut still, t, &frame).is_empty());

        // Neither the whole picture nor the band fits. Do not mix it into
        // the next refresh, even if the edits are far apart.
        still.frame(w, h, Some(&[rect(0, 0, w, 512)]), None, true, t);
        t += REFRESH_EVERY;
        assert!(finish(&mut still, t, &frame).is_empty());
        let points = [rect(0, 0, 1, 1), rect(w - 1, h - 1, 1, 1)];
        frame[0] ^= 0xff;
        frame[((w * h - 1) * 4) as usize] ^= 0xff;
        still.frame(w, h, Some(&points), None, false, t);
        t += REFRESH_EVERY;
        assert_eq!(
            finish(&mut still, t, &frame),
            [[0, 0, 1024, 64], [0, 704, 1024, 64]]
        );
        assert!(!still.wants_pixels(t + REFRESH_EVERY));
    }

    #[test]
    fn a_refresh_past_its_bound_is_left_to_the_video() {
        let (w, h) = (1920, 1080);
        let mut noise = noise(w, h);
        let px = Some(StillPixels {
            data: &noise,
            stride: (w * 4) as usize,
            rgba: true,
        });
        let mut still = StillRefresh::default();
        let t = Instant::now();
        still.frame(w, h, None, px, false, t);
        still.frame(w, h, Some(&[]), px, false, t + STILL_AFTER);
        still.settle();
        assert!(
            still
                .frame(w, h, Some(&[]), px, false, t + STILL_AFTER)
                .is_empty()
        );
        // Nor is it read again before the picture changes.
        still.frame(w, h, Some(&[]), px, false, t + STILL_AFTER + REFRESH_EVERY);
        assert!(still.in_flight.is_none());

        let mut larger = StillRefresh::with_max_mib(8);
        larger.frame(w, h, None, px, false, t);
        larger.frame(w, h, Some(&[]), px, false, t + STILL_AFTER);
        larger.settle();
        let updates = larger.frame(w, h, Some(&[]), px, false, t + STILL_AFTER);
        for pixel in noise.as_chunks_mut::<4>().0 {
            pixel.swap(0, 2);
        }
        assert_eq!(area(&tiles_of(&updates, &noise, w)), (w * h) as u32);
        assert!(matches!(
            updates.last(),
            Some(StillUpdate::Tile { more: false, .. })
        ));
    }

    /// Seven noisy bands exceed one MiB. The eighth is a flat background.
    fn rejected() -> (StillRefresh, Vec<u8>, Instant) {
        let mut frame = noise(1024, 512);
        frame[448 * 1024 * 4..].fill(42);
        let mut still = StillRefresh::with_max_mib(1);
        let t = Instant::now();
        still.frame(1024, 512, None, None, false, t);
        let t = t + STILL_AFTER;
        still.frame(1024, 512, Some(&[]), pixels_of(&frame, 1024), false, t);
        still.settle();
        assert!(still.frame(1024, 512, Some(&[]), None, false, t).is_empty());
        assert!(!still.wants_pixels(t + REFRESH_EVERY));
        (still, frame, t)
    }

    #[test]
    fn a_recovered_background_follows_the_change_without_taking_another_turn() {
        let (mut s, mut frame, t) = rejected();
        frame[..384 * 4096].fill(0);
        frame[447 * 4096] ^= 255;
        frame[448 * 4096 - 4] ^= 255;
        let changes = [
            rect(0, 0, 1024, 384),
            rect(0, 447, 1, 1),
            rect(1023, 447, 1, 1),
        ];
        s.frame(1024, 512, Some(&changes), None, false, t);
        let t = t + REFRESH_EVERY;
        s.frame(1024, 512, Some(&[]), pixels_of(&frame, 1024), false, t);
        s.settle();
        let updates = s.frame(1024, 512, Some(&[]), None, false, t);
        let rects = tiles_of(&updates, &frame, 1024);
        assert_eq!(area(&rects), 1024 * 512);
        assert_eq!(rects.last(), Some(&[0, 448, 1024, 64]));
        let mut ends = Vec::new();
        let mut bytes = 0;
        for update in updates {
            let StillUpdate::Tile {
                stamp, png, more, ..
            } = update
            else {
                panic!()
            };
            bytes += png.len();
            if !more {
                ends.push(stamp);
            }
        }
        assert!(bytes <= 1 << 20);
        let [first, last] = ends[..] else {
            panic!("expected the change and its background to end separately");
        };
        assert!((1..(1 << 31)).contains(&last.wrapping_sub(first)));
        #[cfg(target_os = "linux")]
        assert!(!s.settled_at(1024, 512), "a page may have no saved tile");
        let t = t + REFRESH_EVERY;
        assert!(s.frame(1024, 512, Some(&[]), None, false, t).is_empty());
        assert!(!s.wants_pixels(t));
        let t = t + Duration::from_millis(1);
        let clear = s.frame(1024, 512, Some(&[rect(10, 511, 1, 1)]), None, false, t);
        assert!(
            matches!(&clear[..], [StillUpdate::Clear { rects, .. }] if rects == &[[0, 496, 16, 16]])
        );
        assert!(s.wants_pixels(t + STILL_AFTER));
    }

    #[test]
    fn a_page_that_joins_gets_the_edit_and_then_what_was_saved() {
        let edit = rect(0, 0, 16, 16);
        for reaches in [false, true] {
            let (mut s, mut frame, t) = rejected();
            frame[0] ^= 255;
            let mut changes = vec![edit];
            if reaches {
                // The saved strip is stale from here on.
                frame[1024 * 1024 * 2 - 4] ^= 255;
                changes.push(rect(1023, 511, 1, 1));
            }
            s.frame(1024, 512, Some(&changes), None, false, t);
            let joined = s.frame(1024, 512, Some(&[]), None, true, t);
            assert!(matches!(joined[..], [StillUpdate::Restart { .. }]));
            let t = t + REFRESH_EVERY;
            s.frame(1024, 512, Some(&[]), pixels_of(&frame, 1024), false, t);
            s.settle();
            let updates = s.frame(1024, 512, Some(&[]), None, false, t);
            let end = |u: &StillUpdate| matches!(u, StillUpdate::Tile { more: false, .. });
            let own = 1 + updates.iter().position(end).expect("the edit ends");
            let sent = tiles_of(&updates[..own], &frame, 1024);
            assert!(sent.iter().any(|r| r[..2] == [0, 0]), "{sent:?}");
            let saved = tiles_of(&updates[own..], &frame, 1024);
            assert!(
                saved.iter().all(|r| !sent.contains(r)),
                "sent twice: {saved:?}"
            );
            assert_eq!(
                saved.contains(&[0, 448, 1024, 64]),
                !reaches || !sent.contains(&[0, 448, 1024, 64])
            );
            assert!(!s.wants_pixels(t + REFRESH_EVERY));
        }
    }

    #[test]
    fn a_change_with_a_short_last_strip_leaves_its_full_strips_out_of_the_background() {
        let (mut s, mut frame, t) = rejected();
        frame[..64 * 4096].fill(42);
        frame[64 * 4096] ^= 255;
        s.frame(1024, 512, Some(&[rect(0, 0, 1024, 80)]), None, true, t);
        let t = t + REFRESH_EVERY;
        s.frame(1024, 512, Some(&[]), pixels_of(&frame, 1024), false, t);
        s.settle();
        let updates = s.frame(1024, 512, Some(&[]), None, false, t);
        assert_eq!(
            tiles_of(&updates, &frame, 1024),
            [[0, 0, 1024, 64], [0, 64, 1024, 16], [0, 448, 1024, 64]]
        );
    }

    /// Twenty cheaper strips leave too little room for either of the next two in one MiB.
    #[test]
    fn a_retry_keeps_room_for_background_strips_when_shared_ones_fill_the_cache() {
        let (w, h) = (2048, 960);
        let mut frame = noise(w, h);
        for i in 0..22 {
            let rows = if i < 20 { 6 } else { 7 };
            frame[(i * 32 + rows) * 8192..(i + 1) * 32 * 8192].fill(42);
        }
        let mut s = StillRefresh::with_max_mib(2);
        let t = Instant::now();
        s.frame(w, h, None, None, false, t);
        let t = t + STILL_AFTER;
        s.frame(w, h, Some(&[]), pixels_of(&frame, w), false, t);
        s.settle();
        assert!(s.frame(w, h, Some(&[]), None, false, t).is_empty());
        frame[0] ^= 255;
        s.frame(w, h, Some(&[rect(0, 0, w, 656)]), None, true, t);
        let t = t + REFRESH_EVERY;
        s.frame(w, h, Some(&[]), pixels_of(&frame, w), false, t);
        s.settle();
        let updates = s.frame(w, h, Some(&[]), None, false, t);
        let sent = tiles_of(&updates, &frame, w);
        assert_eq!(
            &sent[20..],
            [[0, 640, 2048, 16], [0, 640, 2048, 32], [0, 672, 2048, 32]]
        );
    }

    #[test]
    fn a_single_tile_retry_does_not_save_the_change_again() {
        let mut frame = noise(1024, 512);
        let mut s = StillRefresh::with_max_mib(1);
        let t = Instant::now();
        s.frame(1024, 512, None, None, false, t);
        let t = t + STILL_AFTER;
        s.frame(1024, 512, Some(&[]), pixels_of(&frame, 1024), false, t);
        s.settle();
        frame[..64 * 4096].fill(42);
        s.frame(1024, 512, Some(&[rect(0, 0, 1024, 64)]), None, false, t);
        let t = t + REFRESH_EVERY;
        s.frame(1024, 512, Some(&[]), pixels_of(&frame, 1024), false, t);
        s.settle();
        let updates = s.frame(1024, 512, Some(&[]), None, false, t);
        assert_eq!(tiles_of(&updates, &frame, 1024), [[0, 0, 1024, 64]]);
    }

    #[test]
    fn a_window_that_closes_brings_back_what_it_left_of_the_screen() {
        // A window of noise in a flat screen, across a part of every tile it touches.
        let (noisy, mut frame) = (noise(1024, 768), vec![42; 1024 * 768 * 4]);
        for row in 50..650 {
            let at = (row * 1024 + 100) * 4;
            frame[at..at + 800 * 4].copy_from_slice(&noisy[at..at + 800 * 4]);
        }
        let mut s = StillRefresh::with_max_mib(1);
        let t = Instant::now();
        s.frame(1024, 768, None, None, false, t);
        let t = t + STILL_AFTER;
        s.frame(1024, 768, Some(&[]), pixels_of(&frame, 1024), false, t);
        s.settle();
        assert!(s.frame(1024, 768, Some(&[]), None, false, t).is_empty());
        frame.fill(42);
        let window = rect(100, 50, 800, 600);
        s.frame(1024, 768, Some(&[window]), None, false, t);
        let t = t + REFRESH_EVERY;
        s.frame(1024, 768, Some(&[]), pixels_of(&frame, 1024), false, t);
        s.settle();
        let updates = s.frame(1024, 768, Some(&[]), None, false, t);
        let end = |u: &StillUpdate| matches!(u, StillUpdate::Tile { more: false, .. });
        let own = 1 + updates.iter().position(end).expect("the change ends");
        assert_eq!(updates[own..].iter().filter(|u| end(u)).count(), 1);
        // Only the rows of tiles below the window were whole when they were read.
        assert_eq!(
            tiles_of(&updates[own..], &frame, 1024),
            [[0, 704, 1024, 64]]
        );
    }

    #[test]
    fn strips_of_a_photograph_are_not_kept() {
        let tile = |y, bytes| (rect(0, y, 64, 16), vec![0; bytes]);
        let kept = keep(vec![tile(0, 1025), tile(16, 1024), tile(32, 10)]);
        assert_eq!(kept, [tile(32, 10), tile(16, 1024)]);
        let kept = keep(vec![(rect(0, 0, 1024, 1024), vec![0; 1 << 20]), tile(0, 1)]);
        assert_eq!(kept, [tile(0, 1)], "the smallest, within one MiB");
    }

    #[test]
    fn only_damage_since_the_saved_read_counts_across_zero() {
        for (read, damage, valid) in [
            (0, u32::MAX, true),
            (u32::MAX, u32::MAX, true),
            (u32::MAX, 0, false),
        ] {
            let mut s = StillRefresh::default();
            s.restart(16, 16);
            s.stamp = 1;
            s.anchor = read;
            s.dirty[0] = false;
            s.changed_at[0] = damage;
            s.pending = Some(Pending {
                stamp: read,
                tiles: vec![(rect(0, 0, 16, 16), vec![42])],
            });
            s.advance(read, 16, 16, &mut Vec::new());
            assert_eq!(s.unchanged(1).len(), usize::from(valid));
        }
    }

    #[test]
    fn a_pause_expires_saved_pixels_even_if_the_gap_wraps() {
        let mut s = StillRefresh {
            stamp: 1,
            pending: Some(Pending {
                stamp: 0,
                tiles: vec![(rect(0, 0, 16, 16), vec![42])],
            }),
            ..StillRefresh::default()
        };
        s.advance(2, 16, 16, &mut Vec::new());
        assert!(s.pending.is_none());
    }

    #[test]
    fn a_partial_change_keeps_its_own_pixels_and_invalidates_the_saved_band() {
        let (mut s, mut frame, t) = rejected();
        frame[480 * 4096] ^= 255;
        s.frame(1024, 512, Some(&[rect(0, 480, 1, 1)]), None, false, t);
        let t = t + REFRESH_EVERY;
        s.frame(1024, 512, Some(&[]), pixels_of(&frame, 1024), false, t);
        s.settle();
        let block = s.frame(1024, 512, Some(&[]), None, false, t);
        assert_eq!(tiles_of(&block, &frame, 1024), [[0, 480, 16, 16]]);
        frame[..448 * 4096].fill(0);
        s.frame(1024, 512, Some(&[rect(0, 0, 1024, 448)]), None, false, t);
        let t = t + REFRESH_EVERY;
        s.frame(1024, 512, Some(&[]), pixels_of(&frame, 1024), false, t);
        s.settle();
        let first = s.frame(1024, 512, Some(&[]), None, false, t);
        assert_eq!(area(&tiles_of(&first, &frame, 1024)), 1024 * 448);
        assert!(
            s.frame(1024, 512, Some(&[]), None, false, t + REFRESH_EVERY)
                .is_empty()
        );
        assert!(!s.wants_pixels(t + REFRESH_EVERY));
    }

    #[test]
    fn the_still_limit_is_bounded_for_direct_callers() {
        assert_eq!(StillRefresh::default().max_bytes, 4 << 20);
        assert_eq!(StillRefresh::with_max_mib(0).max_bytes, 1 << 20);
        assert_eq!(StillRefresh::with_max_mib(255).max_bytes, 8 << 20);
    }

    /// The tiles a refresh is cut into, the last alone saying it ends the refresh.
    #[test]
    fn a_picture_wider_than_a_tile_is_cut_across_and_its_last_tile_ends_it() {
        let (w, h) = (7680, 40);
        let flat = vec![0x40u8; (w * h * 4) as usize];
        let px = Some(StillPixels {
            data: &flat,
            stride: (w * 4) as usize,
            rgba: false,
        });
        let mut still = StillRefresh::default();
        let t = Instant::now();
        still.frame(w, h, None, px, false, t);
        still.frame(w, h, Some(&[]), px, false, t + STILL_AFTER);
        still.settle();
        let (rects, more): (Vec<[u16; 4]>, Vec<bool>) = still
            .frame(w, h, Some(&[]), px, false, t + STILL_AFTER)
            .iter()
            .filter_map(|u| match u {
                StillUpdate::Tile { rect, more, .. } => Some((*rect, *more)),
                _ => None,
            })
            .unzip();
        assert!(
            rects
                .iter()
                .all(|r| i32::from(r[2]) * i32::from(r[3]) <= TILE_PIXELS),
            "{rects:?}"
        );
        assert_eq!(area(&rects), (w * h) as u32);
        assert!(
            more.len() > 1 && more.iter().rev().skip(1).all(|m| *m) && more.last() == Some(&false),
            "{more:?}"
        );
    }

    #[test]
    fn rgba_rows_come_out_as_the_same_colors() {
        let a = picture(5);
        let rgba: Vec<u8> = a
            .as_chunks::<4>()
            .0
            .iter()
            .flat_map(|p| [p[2], p[1], p[0], p[3]])
            .collect();
        let mut still = StillRefresh::default();
        let t = Instant::now();
        let px = Some(StillPixels {
            data: &rgba,
            stride: (W * 4) as usize,
            rgba: true,
        });
        still.frame(W, H, None, px, false, t);
        still.frame(W, H, Some(&[]), px, false, t + STILL_AFTER);
        still.settle();
        let whole = still.frame(W, H, Some(&[]), px, false, t + STILL_AFTER);
        assert_eq!(area(&tiles(&whole, &a)), (W * H) as u32);
    }

    /// `rect` of an RGBA `frame` as wide as `w`, as the GPU hands a band over once it crossed.
    #[cfg(target_os = "linux")]
    fn band_of(frame: &[u8], w: i32, rect: Rectangle<i32, Physical>) -> GpuReadback {
        let rows: Vec<u8> = (rect.loc.y..rect.loc.y + rect.size.h)
            .flat_map(|y| {
                let at = ((y * w + rect.loc.x) * 4) as usize;
                &frame[at..at + rect.size.w as usize * 4]
            })
            .copied()
            .collect();
        let rows: &'static [u8] = rows.leak();
        GpuReadback {
            // SAFETY: the leaked rows stay readable.
            slot: Arc::new(unsafe {
                crate::computer_use::ReadbackSlot::new(0, rows.as_ptr(), rows.len())
            }),
            sync: smithay::backend::renderer::sync::SyncPoint::signaled(),
            len: rows.len(),
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_frame_the_gpu_holds_is_read_in_bands_and_sent_whole() {
        let (w, h) = (1920, 1080);
        let tick = Duration::from_millis(16);
        // `band_of` hands RGBA over, whose red is the BGRA picture's blue.
        let a = picture_of(w, h, 9);
        let bgra: Vec<u8> = a
            .as_chunks::<4>()
            .0
            .iter()
            .flat_map(|p| [p[2], p[1], p[0], p[3]])
            .collect();
        let mut still = StillRefresh::default();
        let t = Instant::now();
        still.frame(w, h, None, None, false, t);
        assert!(still.read_back(t).is_none(), "the screen is not still yet");
        let t = t + STILL_AFTER;
        still.frame(w, h, Some(&[]), None, false, t);
        let mut read = still.read_back(t).expect("a refresh is due");
        assert!(still.read_back(t).is_none(), "one refresh at a time");
        let mut bands = Vec::new();
        while let Some(band) = read.next_band(tick) {
            read.push(band, band_of(&a, w, band));
            bands.push(band);
        }
        drop(read);
        assert!(bands.len() > 1, "{bands:?}");
        assert!(
            bands
                .iter()
                .rev()
                .skip(1)
                .all(|b| b.size.w * b.size.h >= BAND_PIXELS - b.size.w),
            "{bands:?}"
        );
        assert_eq!(bands.iter().map(|b| b.size.h).sum::<i32>(), h);
        still.settle();
        let whole = still.frame(w, h, Some(&[]), None, false, t);
        assert_eq!(area(&tiles_of(&whole, &bgra, w)), (w * h) as u32);

        // Once still again, only the changed block is read.
        let t = t + Duration::from_secs(1);
        still.frame(w, h, Some(&[rect(50, 70, 10, 1)]), None, false, t);
        let t = t + STILL_AFTER;
        still.frame(w, h, Some(&[]), None, false, t);
        let read = still.read_back(t).expect("a refresh is due");
        assert_eq!(read.next_band(tick), Some(rect(48, 64, 16, 16)));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_read_a_change_gives_up_is_due_again_and_one_left_is_not() {
        let (w, h) = (1920, 1080);
        let tick = Duration::from_millis(16);
        let a = picture_of(w, h, 9);
        let mut still = StillRefresh::default();
        let mut t = Instant::now();
        still.frame(w, h, None, None, false, t);
        t += STILL_AFTER;
        still.frame(w, h, Some(&[]), None, false, t);
        let mut read = still.read_back(t).expect("a refresh is due");
        let band = read.next_band(tick).unwrap();
        read.push(band, band_of(&a, w, band));
        // Damage on the frame after cancels it, whichever thread sees the change first.
        still.frame(w, h, Some(&[rect(0, 0, 4, 4)]), None, false, t);
        assert!(read.next_band(tick).is_none());
        drop(read);
        still.settle();
        assert!(still.frame(w, h, Some(&[]), None, false, t).is_empty());
        t += STILL_AFTER + REFRESH_EVERY;
        still.frame(w, h, Some(&[]), None, false, t);
        let read = still.read_back(t).expect("the refresh is due again");
        assert_eq!(read.rect, rect(0, 0, w, h));

        // A renderer with nothing to read into leaves the screen to the video until it changes.
        read.leave();
        still.settle();
        t += STILL_AFTER + REFRESH_EVERY;
        assert!(still.frame(w, h, Some(&[]), None, false, t).is_empty());
        assert!(still.read_back(t).is_none());
    }

    /// A capture that sends no tiles still opens by dropping those of the one it replaced, with a
    /// stamp later than any of theirs.
    #[test]
    fn a_capture_opens_with_a_reset_past_every_earlier_stamp() {
        let mut still = StillRefresh::default();
        let first = still.frame(320, 192, None, None, false, Instant::now());
        let StillUpdate::Reset { stamp: shown, .. } = first[0] else {
            panic!("a first frame resets: {first:?}");
        };
        let opened = opening(320, 192);
        assert!(
            matches!(opened[..], [StillUpdate::Reset { stamp, width: 320, height: 192 }] if stamp > shown),
            "{opened:?}"
        );
    }
}
