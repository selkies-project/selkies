/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The CPU encode path: JPEG through turbojpeg in horizontal stripes, and H.264 through the
//! build's software encoder — libx264 with the `gpl` feature, Cisco OpenH264 without it
//! (`software_encoder`) — as one whole-frame session.
//!
//! JPEG frames are split into stripes coded in parallel via rayon; each stripe is hashed against
//! the previous frame for change detection, and only dirty stripes are sent, statelessly. H.264
//! is one region covering the frame, its encoder kept across frames for inter-prediction, and
//! both libraries emit the same wire framing. Both run the same per-region send and cleanup
//! decision (`encode_cpu`).

use super::codec::{Codec, push_jpeg_header};
#[cfg(feature = "gpl")]
use super::codec::{
    FRAME_DELTA, FRAME_INTRA, FRAME_KEY, h264_dpb_frames, h264_level, h264_reference_level,
    push_video_header,
};
#[cfg(feature = "gpl")]
use super::convert::{convert_to_nv12_mt, convert_to_yuv_mt, convert_to_yuv10_mt, sample_bytes};
#[cfg(feature = "gpl")]
use super::frame_rate::FrameRate;
use super::reference::Reference;
#[cfg(feature = "gpl")]
use super::reference::{Invalidation, ReferenceWindow};
#[cfg(feature = "gpl")]
use super::session::PeakOffset;
#[cfg(feature = "gpl")]
use super::sps::{WideFrameNum, h264_frame_num_range};
use crate::CaptureSettings;
use crate::ledger::{BlockLedger, RefinePace, RefreshPace};
use crate::pipeline::{Cleanup, Damage};
use rayon::prelude::*;
use smithay::utils::{Physical, Rectangle};
#[cfg(feature = "gpl")]
use std::ffi::CString;
#[cfg(feature = "gpl")]
use std::ptr;
use std::sync::Arc;

/// Upper bound on the horizontal stripes the CPU encoder splits a frame into, so the
/// persistent per-stripe state vector can be reserved to a fixed capacity once, up front.
///
/// With the vector reserved to this size at startup, the per-frame resize to the actual stripe count
/// stays a cheap in-place adjustment that preserves each stripe's reused encoder and scratch buffers,
/// rather than a reallocation that would churn them whenever the count changes.
pub const MAX_STRIPE_CAPACITY: usize = 64;

thread_local! {
    /// Reused libjpeg-turbo compressor kept per worker thread to avoid paying a
    /// `tjInitCompress`/`tjDestroy` round trip for every stripe of every frame.
    ///
    /// The striped JPEG path compresses one stripe per rayon worker, so the compressor is
    /// thread-local rather than shared: each worker creates its own lazily on first use and then
    /// holds it for the process lifetime. Making it thread-local also sidesteps the locking a shared
    /// compressor would otherwise need across the parallel stripe encoders.
    static JPEG_COMPRESSOR: std::cell::RefCell<Option<turbojpeg::Compressor>> =
        const { std::cell::RefCell::new(None) };
}

/// Process-global lock that serializes libx264 encoder open/close, because those calls are
/// not thread-safe yet several captures in one process open their sessions concurrently.
///
/// libx264 mutates process-global state inside `x264_encoder_open`/`x264_encoder_close`, so two
/// capture instances sharing one process can race that state and corrupt the heap. The lock is
/// deliberately held only around open and close, never around `x264_encoder_encode`, so
/// serializing setup costs nothing in the hot per-frame encode path.
#[cfg(feature = "gpl")]
static X264_OPEN_CLOSE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// The UMH motion search range of every x264 session, in pixels: wide enough to find a window
/// or a page whose speed or direction changes by that much between two frames. Steady motion
/// needs less, as the blocks before predict it. A drag of 96 pixels a frame that turns takes
/// 1.4 to 2.8 times the bytes over 32 pixels and 2.4 to 4.6 times over 24, at the same PSNR.
#[cfg(feature = "gpl")]
const X264_ME_RANGE: i32 = 64;

/// Narrow UMH search range used when the same-frame motion-innovation classifier confirms
/// that all changed regions are explained within x264's local/predicted search window.
#[cfg(feature = "gpl")]
const X264_ADAPTIVE_ME_NARROW: i32 = 24;

#[cfg(feature = "gpl")]
thread_local! {
    static ME_RANGE: std::cell::Cell<i32> = const { std::cell::Cell::new(X264_ME_RANGE) };
    static ADAPTIVE_ME_NARROW: std::cell::Cell<i32> =
        const { std::cell::Cell::new(X264_ADAPTIVE_ME_NARROW) };
    #[cfg(test)]
    static ADAPTIVE_ME_STATS: std::cell::Cell<(u64, u64)> = const { std::cell::Cell::new((0, 0)) };
}

#[cfg(all(feature = "gpl", test))]
fn reset_adaptive_me_stats() {
    ADAPTIVE_ME_STATS.set((0, 0));
}

#[cfg(all(feature = "gpl", test))]
fn take_adaptive_me_stats() -> (u64, u64) {
    ADAPTIVE_ME_STATS.replace((0, 0))
}

/// Open the x264 sessions this thread opens from now on with a fixed motion search range of
/// `range` pixels in place of `X264_ME_RANGE` (disabling adaptive range switching so
/// fixed-range benchmarks and tests keep their documented meaning); a session already open
/// keeps its own.
#[cfg(feature = "gpl")]
#[doc(hidden)]
pub fn set_x264_me_range(range: i32) {
    ME_RANGE.set(range);
    ADAPTIVE_ME_NARROW.set(0);
}

/// Set the narrow UMH search range for adaptive motion-range switching on this thread (`0`
/// disables adaptive switching for fixed-range baselines; positive values below `ME_RANGE`
/// enable adaptive switching).
#[cfg(feature = "gpl")]
#[doc(hidden)]
pub fn set_x264_adaptive_me_narrow(range: i32) {
    ADAPTIVE_ME_NARROW.set(range);
}

/// Per-frame luma view handed to [`AdaptiveMeRange::classify`] before `x264_encoder_encode`.
#[cfg(feature = "gpl")]
struct LumaFrame<'a> {
    y_plane: &'a [u8],
    stride: usize,
    bit_depth: u32,
    mb_info: &'a [u8],
    is_idr: bool,
}

/// Conservative same-frame motion-innovation classifier on a `1/8`-scale box-filtered luma
/// thumbnail. Defaults to `base_range` (64 px) whenever any changed region exhibits
/// unexplained large motion (such as a sudden fast window drag or direction reversal), and
/// narrows `i_me_range` to `narrow_range` when dirty patches are explained within `±16 px`
/// of zero motion or the previous frame's dominant translation (steady scrolls and video).
#[cfg(feature = "gpl")]
struct AdaptiveMeRange {
    width: usize,
    height: usize,
    tw: usize,
    th: usize,
    base_range: i32,
    narrow_range: i32,
    /// Unblurred 1/8-scale luma thumbnail (updated incrementally on dirty MBs via `mb_info`).
    raw_thumb: Vec<u8>,
    /// 2×2-smoothed (16×16 effective Nyquist-antialiased) thumbnails for phase-invariant matching.
    prev_thumb: Vec<u8>,
    curr_thumb: Vec<u8>,
    has_prev: bool,
    /// Previous frame's dominant translation in `1/8`-thumbnail cells `(dx, dy)`.
    prev_motion: (i32, i32),
}

#[cfg(feature = "gpl")]
impl AdaptiveMeRange {
    /// Creates a classifier for an `i32` encoder frame size and `(base_range, narrow_range)`
    /// pair. Non-positive dimensions or invalid ranges disable classification (returning
    /// `base_range` unconditionally).
    fn new(width: i32, height: i32, base_range: i32, narrow_range: i32) -> Self {
        let (width, height) = match (usize::try_from(width), usize::try_from(height)) {
            (Ok(w), Ok(h)) if w > 0 && h > 0 => (w, h),
            _ => (0, 0),
        };
        let tw = width / 8;
        let th = height / 8;
        let len = tw.saturating_mul(th);
        Self {
            width,
            height,
            tw,
            th,
            base_range,
            narrow_range,
            raw_thumb: vec![0; len],
            prev_thumb: vec![0; len],
            curr_thumb: vec![0; len],
            has_prev: false,
            prev_motion: (0, 0),
        }
    }

    /// Returns whether adaptive range switching is active for this session.
    fn is_enabled(&self) -> bool {
        self.narrow_range > 0
            && self.narrow_range < self.base_range
            && self.tw >= 12
            && self.th >= 12
    }

    /// Builds the 2×2-smoothed `curr_thumb` from `raw_thumb` so half-cell (4 px) shifts do not
    /// suffer severe phase aliasing on sharp text edges.
    fn build_smooth_thumb(&mut self) {
        let tw = self.tw;
        let th = self.th;
        for ty in 0..th.saturating_sub(1) {
            let r0 = ty * tw;
            let r1 = r0 + tw;
            for tx in 0..tw.saturating_sub(1) {
                let sum = u32::from(self.raw_thumb[r0 + tx])
                    + u32::from(self.raw_thumb[r0 + tx + 1])
                    + u32::from(self.raw_thumb[r1 + tx])
                    + u32::from(self.raw_thumb[r1 + tx + 1]);
                self.curr_thumb[r0 + tx] = ((sum + 2) >> 2) as u8;
            }
            self.curr_thumb[r0 + tw - 1] = self.raw_thumb[r0 + tw - 1];
        }
        let last = (th - 1) * tw;
        self.curr_thumb[last..last + tw].copy_from_slice(&self.raw_thumb[last..last + tw]);
    }

    /// Averages rows 1 and 5 across an 8×8 8-bit luma cell at `(x0, y0)` into one thumbnail byte.
    #[inline]
    fn box_avg_8x8_8bit(y_plane: &[u8], stride: usize, x0: usize, y0: usize) -> u8 {
        let mut sum = 0u32;
        for row in [1usize, 5] {
            let start = (y0 + row) * stride + x0;
            let r: [u8; 8] = y_plane[start..start + 8].try_into().unwrap();
            sum += u32::from(r[0])
                + u32::from(r[1])
                + u32::from(r[2])
                + u32::from(r[3])
                + u32::from(r[4])
                + u32::from(r[5])
                + u32::from(r[6])
                + u32::from(r[7]);
        }
        ((sum + 8) >> 4) as u8
    }

    /// Averages rows 1 and 5 across an 8×8 high-bit-depth (`> 8`-bit LE `u16`) luma cell at
    /// `(x0, y0)`, shifting right by `shift = bit_depth - 8` into one 8-bit thumbnail byte.
    #[inline]
    fn box_avg_8x8_high(y_plane: &[u8], stride: usize, x0: usize, y0: usize, shift: u32) -> u8 {
        let mut sum = 0u32;
        for row in [1usize, 5] {
            let start = (y0 + row) * stride + x0 * 2;
            let slice = &y_plane[start..start + 16];
            for &px in slice.as_chunks::<2>().0 {
                sum += u32::from(u16::from_le_bytes(px) >> shift);
            }
        }
        ((sum + 8) >> 4) as u8
    }

    /// Sums horizontal and vertical neighbor differences across a 4×4 thumbnail patch at
    /// `(px, py)` to measure whether the patch has enough texture for motion matching.
    #[inline]
    fn patch_grad(thumb: &[u8], tw: usize, px: usize, py: usize) -> u32 {
        let mut g = 0u32;
        for dy in 0..4 {
            let row = (py + dy) * tw + px;
            let next_row = row + tw;
            for dx in 0..4 {
                let c = i32::from(thumb[row + dx]);
                let r = i32::from(thumb[row + dx + 1]);
                let d = i32::from(thumb[next_row + dx]);
                g += (c - r).unsigned_abs() + (c - d).unsigned_abs();
            }
        }
        g
    }

    /// Computes the 4×4 sum of absolute differences between `curr` at `(px, py)` and `prev` at
    /// `(px - dx, py - dy)` in thumbnail cell coordinates (caller guarantees in-bounds coords).
    #[inline]
    fn patch_sad(
        curr: &[u8],
        prev: &[u8],
        tw: usize,
        px: usize,
        py: usize,
        dx: i32,
        dy: i32,
    ) -> u32 {
        let rx = (px as i32 - dx) as usize;
        let ry = (py as i32 - dy) as usize;
        let mut sad = 0u32;
        for row in 0..4 {
            let c_off = (py + row) * tw + px;
            let p_off = (ry + row) * tw + rx;
            let c: [u8; 4] = curr[c_off..c_off + 4].try_into().unwrap();
            let p: [u8; 4] = prev[p_off..p_off + 4].try_into().unwrap();
            sad += u32::from(c[0].abs_diff(p[0]))
                + u32::from(c[1].abs_diff(p[1]))
                + u32::from(c[2].abs_diff(p[2]))
                + u32::from(c[3].abs_diff(p[3]));
        }
        sad
    }

    /// Analyzes the current luma plane before `x264_encoder_encode` and returns the safe UMH
    /// `i_me_range` for this frame (`narrow_range` or `base_range`).
    fn classify(&mut self, frame: &LumaFrame<'_>) -> i32 {
        if !self.is_enabled() {
            return self.base_range;
        }
        let range = self.classify_inner(frame);
        #[cfg(test)]
        {
            let (n, w) = ADAPTIVE_ME_STATS.get();
            if range == self.narrow_range {
                ADAPTIVE_ME_STATS.set((n + 1, w));
            } else {
                ADAPTIVE_ME_STATS.set((n, w + 1));
            }
        }
        range
    }

    /// Runs the two-stage motion-innovation check over the incremental 1/8-scale thumbnail to
    /// choose between `narrow_range` and `base_range` with 0-frame widening lag.
    ///
    /// Mechanism:
    /// 1. Incrementally refreshes dirty macroblocks from `mb_info` (still frames exit before
    ///    smoothing) and builds a 2×2-smoothed thumbnail.
    /// 2. Selects up to 24 well-spaced textured 4×4 patches (32×32 source pixels) overlapping any
    ///    dirty macroblock inside the dirty bounding box.
    /// 3. Stage 1 checks each patch within `±16 px` (`±2` cells) of `{0, prev_motion}` (omitting
    ///    only out-of-bounds `prev_motion` candidates so fast drags into a scroll border strip
    ///    still reach Stage 2). If all patches match (`SAD <= 64`), narrows to `narrow_range`.
    /// 4. Stage 2 probes spatially distributed unexplained patches across `±128 px` (step 1 on the
    ///    smoothed thumbnail so odd-cell displacements like 120 px = 15 cells match exactly) and
    ///    widens to `base_range` on frame `t` when partial-screen changes find `>= 2` far hits or
    ///    full-screen changes find a rigid-body consensus pair (`Δ <= 2` cells). Updating
    ///    `prev_motion` on consensus lets steady fast scrolls re-narrow on subsequent frames.
    fn classify_inner(&mut self, frame: &LumaFrame<'_>) -> i32 {
        let base_range = self.base_range;
        let narrow_range = self.narrow_range;
        let y_plane = frame.y_plane;
        let stride = frame.stride;
        let bit_depth = frame.bit_depth;
        let mb_info = frame.mb_info;
        let is_idr = frame.is_idr;

        let needed = (self.th * 8).saturating_sub(1) * stride
            + self.tw * 8 * if bit_depth > 8 { 2 } else { 1 };
        if y_plane.len() < needed {
            return base_range;
        }

        let mb_w = self.width.div_ceil(16);
        let mb_h = self.height.div_ceil(16);
        let use_mb_info = self.has_prev && mb_info.len() == mb_w * mb_h;
        let shift = bit_depth.saturating_sub(8);

        let mut dirty_mbs = 0usize;
        let mut min_tx = self.tw;
        let mut min_ty = self.th;
        let mut max_tx = 0usize;
        let mut max_ty = 0usize;

        if use_mb_info {
            if !is_idr && mb_info.iter().all(|&b| b != 0) {
                return narrow_range;
            }
            for mby in 0..mb_h {
                let ty0 = mby * 2;
                let ty1 = (ty0 + 2).min(self.th);
                let row_mb = &mb_info[mby * mb_w..(mby + 1) * mb_w];
                for (mbx, &constant) in row_mb.iter().enumerate() {
                    if constant != 0 {
                        continue;
                    }
                    let tx0 = mbx * 2;
                    let tx1 = (tx0 + 2).min(self.tw);
                    dirty_mbs += 1;
                    min_tx = min_tx.min(tx0);
                    min_ty = min_ty.min(ty0);
                    max_tx = max_tx.max(tx1);
                    max_ty = max_ty.max(ty1);
                    for ty in ty0..ty1 {
                        let off = ty * self.tw;
                        for tx in tx0..tx1 {
                            self.raw_thumb[off + tx] = if bit_depth > 8 {
                                Self::box_avg_8x8_high(y_plane, stride, tx * 8, ty * 8, shift)
                            } else {
                                Self::box_avg_8x8_8bit(y_plane, stride, tx * 8, ty * 8)
                            };
                        }
                    }
                }
            }
        } else {
            dirty_mbs = mb_w * mb_h;
            min_tx = 0;
            min_ty = 0;
            max_tx = self.tw;
            max_ty = self.th;
            for ty in 0..self.th {
                let off = ty * self.tw;
                for tx in 0..self.tw {
                    self.raw_thumb[off + tx] = if bit_depth > 8 {
                        Self::box_avg_8x8_high(y_plane, stride, tx * 8, ty * 8, shift)
                    } else {
                        Self::box_avg_8x8_8bit(y_plane, stride, tx * 8, ty * 8)
                    };
                }
            }
        }
        self.build_smooth_thumb();

        if is_idr || !self.has_prev {
            self.has_prev = true;
            self.prev_motion = (0, 0);
            std::mem::swap(&mut self.prev_thumb, &mut self.curr_thumb);
            return base_range;
        }
        if dirty_mbs == 0 {
            std::mem::swap(&mut self.prev_thumb, &mut self.curr_thumb);
            return narrow_range;
        }

        let bx0 = min_tx.max(2);
        let by0 = min_ty.max(2);
        let bx1 = max_tx.min(self.tw.saturating_sub(5));
        let by1 = max_ty.min(self.th.saturating_sub(5));
        if bx1 <= bx0 || by1 <= by0 {
            std::mem::swap(&mut self.prev_thumb, &mut self.curr_thumb);
            return base_range;
        }

        let gx = 6usize.min((bx1 - bx0).div_ceil(4).max(1));
        let gy = 4usize.min((by1 - by0).div_ceil(4).max(1));
        let mut patches: [(usize, usize, u32); 24] = [(0, 0, 0); 24];
        let mut n_patches = 0usize;
        const MIN_GRAD: u32 = 32;

        for cy in 0..gy {
            let y_lo = by0 + (by1 - by0) * cy / gy;
            let y_hi = (by0 + (by1 - by0) * (cy + 1) / gy).max(y_lo + 1).min(by1);
            for cx in 0..gx {
                let x_lo = bx0 + (bx1 - bx0) * cx / gx;
                let x_hi = (bx0 + (bx1 - bx0) * (cx + 1) / gx).max(x_lo + 1).min(bx1);
                let mut best = (0usize, 0usize, 0u32);
                let step_y = ((y_hi - y_lo) / 3).max(1);
                let step_x = ((x_hi - x_lo) / 3).max(1);
                let mut py = y_lo;
                while py < y_hi {
                    let mut px = x_lo;
                    while px < x_hi {
                        let dirty = !use_mb_info || {
                            let mbx0 = px / 2;
                            let mbx1 = ((px + 3) / 2).min(mb_w - 1);
                            let mby0 = py / 2;
                            let mby1 = ((py + 3) / 2).min(mb_h - 1);
                            let mut any = false;
                            'mb: for mby in mby0..=mby1 {
                                let row = &mb_info[mby * mb_w..];
                                for &constant in &row[mbx0..=mbx1] {
                                    if constant == 0 {
                                        any = true;
                                        break 'mb;
                                    }
                                }
                            }
                            any
                        };
                        if dirty {
                            let g = Self::patch_grad(&self.curr_thumb, self.tw, px, py);
                            if g > best.2 {
                                best = (px, py, g);
                            }
                        }
                        px += step_x;
                    }
                    py += step_y;
                }
                if best.2 >= MIN_GRAD && n_patches < patches.len() {
                    patches[n_patches] = best;
                    n_patches += 1;
                }
            }
        }

        if n_patches < 3 {
            self.prev_motion = (0, 0);
            std::mem::swap(&mut self.prev_thumb, &mut self.curr_thumb);
            return base_range;
        }

        let (pdx, pdy) = self.prev_motion;
        let mut local_dx = [0i32; 24];
        let mut local_dy = [0i32; 24];
        let mut n_explained = 0usize;
        let mut suspect: [(usize, usize, u32); 24] = [(0, 0, 0); 24];
        let mut n_suspect = 0usize;
        let tw_i = self.tw as i32;
        let th_i = self.th as i32;

        for &(px, py, _grad) in &patches[..n_patches] {
            let mut best_sad = u32::MAX;
            let mut best_mv = (0i32, 0i32);

            if pdx != 0 || pdy != 0 {
                let prx = px as i32 - pdx;
                let pry = py as i32 - pdy;
                if prx >= 0 && pry >= 0 && prx + 4 <= tw_i && pry + 4 <= th_i {
                    for oy in -1..=1 {
                        for ox in -1..=1 {
                            let dx = pdx + ox;
                            let dy = pdy + oy;
                            let rx = px as i32 - dx;
                            let ry = py as i32 - dy;
                            if rx >= 0 && ry >= 0 && rx + 4 <= tw_i && ry + 4 <= th_i {
                                let sad = Self::patch_sad(
                                    &self.curr_thumb,
                                    &self.prev_thumb,
                                    self.tw,
                                    px,
                                    py,
                                    dx,
                                    dy,
                                );
                                if sad < best_sad {
                                    best_sad = sad;
                                    best_mv = (dx, dy);
                                }
                            }
                        }
                    }
                }
            }

            if best_sad > 48 {
                'local: for dy in -2..=2 {
                    for dx in -2..=2 {
                        let rx = px as i32 - dx;
                        let ry = py as i32 - dy;
                        if rx >= 0 && ry >= 0 && rx + 4 <= tw_i && ry + 4 <= th_i {
                            let sad = Self::patch_sad(
                                &self.curr_thumb,
                                &self.prev_thumb,
                                self.tw,
                                px,
                                py,
                                dx,
                                dy,
                            );
                            if sad < best_sad {
                                best_sad = sad;
                                best_mv = (dx, dy);
                                if best_sad <= 32 {
                                    break 'local;
                                }
                            }
                        }
                    }
                }
            }

            if best_sad <= 64 {
                local_dx[n_explained] = best_mv.0;
                local_dy[n_explained] = best_mv.1;
                n_explained += 1;
            } else {
                suspect[n_suspect] = (px, py, best_sad);
                n_suspect += 1;
            }
        }

        if n_suspect == 0 {
            if n_explained > 0 {
                local_dx[..n_explained].sort_unstable();
                local_dy[..n_explained].sort_unstable();
                self.prev_motion = (local_dx[n_explained / 2], local_dy[n_explained / 2]);
            }
            std::mem::swap(&mut self.prev_thumb, &mut self.curr_thumb);
            return narrow_range;
        }

        let partial_dirty = dirty_mbs * 4 < mb_w * mb_h * 3;
        let probe_n = n_suspect.min(if partial_dirty { 12 } else { 6 });
        let mut far_dx = [0i32; 12];
        let mut far_dy = [0i32; 12];
        let mut far_hits = 0usize;

        for i in 0..probe_n {
            let (px, py, local_sad) = suspect[i * n_suspect / probe_n];
            let mut best_sad = u32::MAX;
            let mut best_mv = (0i32, 0i32);
            for dy in -16i32..=16 {
                let ry = py as i32 - dy;
                if ry < 0 || ry + 4 > th_i {
                    continue;
                }
                for dx in -16i32..=16 {
                    if dx.abs() <= 2 && dy.abs() <= 2 {
                        continue;
                    }
                    let rx = px as i32 - dx;
                    if rx < 0 || rx + 4 > tw_i {
                        continue;
                    }
                    let sad = Self::patch_sad(
                        &self.curr_thumb,
                        &self.prev_thumb,
                        self.tw,
                        px,
                        py,
                        dx,
                        dy,
                    );
                    if sad < best_sad {
                        best_sad = sad;
                        best_mv = (dx, dy);
                    }
                }
            }
            let outside_pred = (best_mv.0 - pdx).abs() > 2 || (best_mv.1 - pdy).abs() > 2;
            if outside_pred
                && best_sad * 3 < local_sad * 2
                && local_sad.saturating_sub(best_sad) >= 48
            {
                far_dx[far_hits] = best_mv.0;
                far_dy[far_hits] = best_mv.1;
                far_hits += 1;
                if far_hits >= 5 {
                    break;
                }
            }
        }

        let trigger_wide = if partial_dirty {
            far_hits >= 2
        } else {
            (0..far_hits).any(|i| {
                (i + 1..far_hits).any(|j| {
                    (far_dx[i] - far_dx[j]).abs() <= 2 && (far_dy[i] - far_dy[j]).abs() <= 2
                })
            })
        };

        if trigger_wide {
            if far_hits >= 3 {
                let mut sdx = far_dx;
                let mut sdy = far_dy;
                sdx[..far_hits].sort_unstable();
                sdy[..far_hits].sort_unstable();
                let mdx = sdx[far_hits / 2];
                let mdy = sdy[far_hits / 2];
                let agree = (0..far_hits)
                    .filter(|&i| (far_dx[i] - mdx).abs() <= 2 && (far_dy[i] - mdy).abs() <= 2)
                    .count();
                if agree * 2 >= far_hits {
                    self.prev_motion = (mdx, mdy);
                } else {
                    self.prev_motion = (0, 0);
                }
            } else {
                self.prev_motion = (0, 0);
            }
            std::mem::swap(&mut self.prev_thumb, &mut self.curr_thumb);
            return base_range;
        }

        if n_explained >= 3 {
            local_dx[..n_explained].sort_unstable();
            local_dy[..n_explained].sort_unstable();
            self.prev_motion = (local_dx[n_explained / 2], local_dy[n_explained / 2]);
        } else {
            self.prev_motion = (0, 0);
        }
        std::mem::swap(&mut self.prev_thumb, &mut self.curr_thumb);
        narrow_range
    }
}

/// What libx264 adds to a quantizer above 8 bits: its quantizer bounds, a frame's forced
/// quantizer, and the one it reports are all on a scale that starts six below zero for every
/// bit past eight, while the rate factor is not. Added going in and taken off coming out, so a
/// session's quantizers mean what they do at 8 bits whatever its depth.
#[cfg(feature = "gpl")]
fn qp_offset(bit_depth: u32) -> i32 {
    6 * (bit_depth as i32 - 8)
}

/// The rate an x264 session is opened at: the capture's, or 30 frames per second where it names
/// less than one.
#[cfg(feature = "gpl")]
fn x264_frame_rate(fps: f64) -> FrameRate {
    FrameRate::of(if fps < 1.0 { 30.0 } else { fps })
}

/// The decoded picture buffer, in frames, an x264 session opens with for a `width` x `height`
/// picture at `fps` and `bitrate_bps` (0 at a constant quality): what the level it declares
/// admits (`h264_reference_level`), at most `REFERENCE_FRAMES`, and at most `reference_frames`
/// where that is not 0. A 3840x2160 picture at 60 fps fills level 5.2, whose buffer holds five.
#[cfg(feature = "gpl")]
pub fn x264_dpb_frames(
    width: u32,
    height: u32,
    fps: u32,
    bitrate_bps: u64,
    reference_frames: u32,
) -> u32 {
    let dpb = h264_dpb_frames(
        h264_reference_level(h264_level(width, height, fps, bitrate_bps), width, height),
        width,
        height,
    );
    match reference_frames {
        0 => dpb,
        n => dpb.min(n),
    }
}

/// The frames the CPU path's H.264 session predicts from at most under `settings`: the buffer
/// its x264 session opens with (`x264_dpb_frames`), 0 in a build without x264.
pub fn h264_session_references(settings: &CaptureSettings) -> u32 {
    #[cfg(feature = "gpl")]
    {
        let bitrate_bps = if settings.video_cbr_mode {
            u64::from(rate_control(settings).0.unsigned_abs()) * 1000
        } else {
            0
        };
        x264_dpb_frames(
            settings.width.max(0) as u32,
            settings.height.max(0) as u32,
            x264_frame_rate(settings.target_fps).ceil(),
            bitrate_bps,
            settings.video_reference_frames,
        )
    }
    #[cfg(not(feature = "gpl"))]
    {
        let _ = settings;
        0
    }
}

/// Quantizer steps a halving of a capped CRF's key frame is taken to need where it is aimed into
/// the bucket's room (`H264EncoderWrapper::aim_key`, `fit_key`), an encode at most aimed: text
/// keeps 17 steps a halving between quantizers 12 and 35 (10.1 to 4.1 Mbit at 1280x720) where
/// the quantizer's own scale says 6, so an aim of 6 lands a second attempt past the room.
#[cfg(feature = "gpl")]
const KEY_STEPS: f64 = 10.0;

/// Quantizer steps finer than the paint-over one a capped CRF codes a block owed its paint-over
/// at (`ledger::BlockLedger::refresh_owed`): a refinement's, and two more, the predicted frame
/// over a coarser picture landing short of it: a 720p page under a 4 Mbit/s peak came to
/// 48.1 dB at one more and 49.4 at two, where the uncapped session's paint-over leaves it at
/// 48.5.
#[cfg(feature = "gpl")]
const OWED_FINER: u32 = crate::ledger::REFINE_FINER + 2;

/// Quality index steps finer than the session's own a capped CRF refreshes its coarse blocks at
/// (`ledger::BlockLedger::refresh`), one past `ledger::REFRESH_FINER`: refreshing a 720p page of
/// text it coded at quantizer 51, x264 came to 37.7 dB three steps finer, 0.9 dB under the
/// uncapped session's on one to three slice threads, and to 38.5-38.6 four steps finer, within
/// 0.3 dB of it on any, for 3 % more bytes. The uncapped session's own picture moves with its
/// slice threads (37.9-38.8 dB) rather than with the quantizers its scroll ends at, which are
/// coarser than the refresh's (26-29 against 22).
#[cfg(feature = "gpl")]
const X264_REFRESH_FINER: u32 = crate::ledger::REFRESH_FINER + 1;

/// One long-lived libx264 session for a frame, holding the raw `x264_t` handle alongside a
/// mirror of its live parameters so the encoder can be retuned per frame instead of rebuilt.
///
/// Rebuilding an x264 encoder is expensive and forces a fresh IDR, so a session keeps its instance
/// across frames and only nudges CRF, bitrate, VBV, and frame rate live; the tracked `current_*`
/// fields are that mirror, letting a reconfigure skip the FFI call whenever nothing actually changed.
/// `is_i444` (4:4:4 vs 4:2:0) is baked into the encoder's color space at open, so a change to it is
/// one of the few things that forces a full rebuild; `is_cbr` records which rate-control mode was
/// chosen at open and gates which of the live reconfigures apply. The manual `Send` impl exists only
/// because a raw pointer is not `Send` by default and the handle must move onto the encode
/// thread; `Drop` closes it under the global open/close lock for the same reason that lock exists.
#[cfg(feature = "gpl")]
pub struct H264EncoderWrapper {
    encoder: *mut codec_sys::x264::x264_t,
    pub width: i32,
    pub height: i32,
    current_crf: i32,
    pub is_i444: bool,
    /// The bits per sample the session was opened at, baked in as the chroma format is.
    pub bit_depth: u32,
    is_cbr: bool,
    current_bitrate: i32,
    current_vbv: i32,
    current_fps: FrameRate,
    /// The frame rate x264 was opened at, which it budgets a frame by whatever the session's is
    /// now (`told_kbps`), and the level it declared.
    open_fps: FrameRate,
    level_idc: i32,
    /// Open-time parameters retained so a frame-rate change x264 cannot take live can reopen the
    /// session (`reconfigure_rate`).
    threads: i32,
    min_qp: i32,
    max_qp: i32,
    /// The frames the decoder holds, so a lost one can be left out of the predictions and
    /// each frame can name what it predicts from.
    references: ReferenceWindow,
    /// The most frames the decoded picture buffer keeps, 0 for the level's
    /// (`video_reference_frames`), kept for a reopen.
    reference_frames: u32,
    last_reference: Reference,
    /// The stream's `frame_num`, widened from x264's sixteen values to 4096.
    frame_num: WideFrameNum,
    /// The floor the rate control's quantizer stands at now (`reconfigure_floor`), on the
    /// H.264 scale; 0 is x264's own.
    current_min_qp: i32,
    /// The quantizer the next frame is held at whatever the rate control (`hold_quantizer`).
    held_qp: Option<i32>,
    /// The mean quantizer the rate control last coded a frame's rows at, held frames aside.
    last_qp: Option<u32>,
    /// The live rate factor, which x264 reports a frame's mean quantizer against (`last_qp`).
    rf_constant: f64,
    /// The parameters staged for the next frame by a reconfigure since the last one
    /// (`H264EncoderWrapper::params`).
    staged: Option<codec_sys::x264::x264_param_t>,
    /// A capped CRF session's peak (`PeakOffset`): x264's own cap, a VBV, changes how it codes
    /// every frame whether the peak binds or not (a 720p scroll's key frame at quantizer 27 for 22
    /// under a 100 Mbit/s peak it never reached), and is taken only at open, so the session opens
    /// uncapped and the peak is held beside it. A key frame is aimed at half the bucket's room,
    /// as x264's VBV holds a frame to half its buffer's fill: from the start where the last key
    /// frame says it would not fit (`H264EncoderWrapper::aim_key`), else by one encode more where
    /// its first comes out past the room (`H264EncoderWrapper::fit_key`). The quantizer ceiling it
    /// opened with, which
    /// the peak lowers to 51 while it binds.
    peak: Option<PeakOffset>,
    open_qp_max: i32,
    /// The frame the last encode coded (`Coded`), and whether it was coded coarser than the
    /// rate factor for the peak (`coded_capped`).
    coded: Option<Coded>,
    last_capped: bool,
    /// Whether the peak has bound a frame of the session (`holds_cleanup`).
    bound_once: bool,
    /// The last key frame's first attempt (`aim_key`).
    last_key: Option<LastKey>,
    /// The pictures x264 has been handed, attempts again included.
    #[cfg(test)]
    encodes: usize,
    /// Open-time UMH search range ceiling (`ME_RANGE.get()`), live UMH search range, and
    /// same-frame motion-innovation classifier.
    base_me_range: i32,
    current_me_range: i32,
    adaptive_me: AdaptiveMeRange,
    /// The quantizer offset of each macroblock of the next frame, empty where it has none
    /// (`refine_blocks`).
    quant_offsets: Vec<f32>,
    /// The next frame's macroblocks that did not change (`constant_blocks`), as x264's
    /// `mb_info` flags; empty where the source cannot say.
    mb_info: Vec<u8>,
    /// The picture x264 still reads after its last encode (`held_input`).
    held_input: Option<*const u8>,
}

/// A key frame's first attempt (`H264EncoderWrapper::aim_key`): its bits, the quantizer it was
/// planned or held at, the rate factor it was coded under, and whether it was held there.
#[cfg(feature = "gpl")]
#[derive(Clone, Copy, Debug)]
struct LastKey {
    bits: f64,
    qp: f64,
    rf: f64,
    held: bool,
}

/// A frame x264 coded: its bits, the quantizer it was planned or held at, whether it was a key
/// frame, and whether it was held (`hold_quantizer`).
#[cfg(feature = "gpl")]
#[derive(Clone, Copy, Debug)]
struct Coded {
    bits: f64,
    qp: f64,
    key: bool,
    held: bool,
}

/// The planes of a picture handed to x264: 4:2:0 or 4:4:4 planes of either depth, each its
/// stride in bytes, or an 8-bit 4:2:0 picture as NV12.
#[cfg(feature = "gpl")]
#[derive(Clone, Copy)]
enum Input<'a> {
    Planar {
        planes: [&'a [u8]; 3],
        strides: [i32; 3],
    },
    Nv12(&'a Nv12Planes),
}

#[cfg(feature = "gpl")]
unsafe impl Send for H264EncoderWrapper {}

#[cfg(feature = "gpl")]
impl Drop for H264EncoderWrapper {
    fn drop(&mut self) {
        if !self.encoder.is_null() {
            let _guard = X264_OPEN_CLOSE_LOCK
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            unsafe { codec_sys::x264::x264_encoder_close(self.encoder) };
            self.encoder = ptr::null_mut();
        }
    }
}

#[cfg(feature = "gpl")]
impl H264EncoderWrapper {
    /// Open an x264 encoder tuned for real-time screen streaming, or `None` on failure.
    ///
    /// **Why this configuration.** These frames are captured live and must ship immediately, so the
    /// encoder is optimized for latency over compression ratio: the `ultrafast` preset keeps encode
    /// time under the frame budget, and `zerolatency` bars the frame reordering and lookahead
    /// buffering that would otherwise add pipeline delay. Everything below then bends x264 toward the
    /// pipeline's own keyframe and color model instead of its broadcast-oriented defaults.
    ///
    /// 1. **Preset/tune**: starts from the `ultrafast` preset with the `zerolatency` tune, then
    ///    overrides resolution, frame rate (floored to 30 fps when under 1), and thread count.
    /// 2. **Infinite GOP**: `i_keyint_max` is set to x264's infinite sentinel and adaptive scene-cut
    ///    is disabled (`i_scenecut_threshold = 0`), so the encoder never injects an unrequested IDR
    ///    on a scene change — keyframes are purely on-demand via the forced-IDR path, matching the
    ///    strict infinite-GOP model.
    /// 3. **Rate control**:
    ///    - **CBR** (`cbr_mode`): ABR targeting `bitrate_kbps` with a VBV cap pinned to the same
    ///      value (buffer `vbv_kbit`, precomputed by the caller from the frame-time multiplier
    ///      policy) and filler disabled. `max_qp` is the legibility floor (caps how ugly a
    ///      rate-starved frame gets) and `min_qp` the waste ceiling (stops over-spending on easy
    ///      content); both are clamped to 51, and the ceiling is 51 when unset because x264's
    ///      own default admits out-of-spec quantizers above it that exist only to force skips
    ///      when the VBV underflows, which leaves rows of the picture frozen on old content. A
    ///      budget the content cannot meet overshoots instead, as NVENC and libvpx do.
    ///    - **CRF** (default): constant-quality with `f_rf_constant = crf`. A positive
    ///      `vbv_kbit` and `bitrate_kbps` cap it at that peak with a buffer of that size, held
    ///      beside x264 (`PeakOffset`): the session opens as an uncapped one, and where the peak
    ///      binds the rate factor rises, up to 51, so content the cap starves overshoots it
    ///      rather than freezes. A `vbv_kbit` or `bitrate_kbps` of 0 leaves it uncapped.
    /// 4. **Color**: I444 at full range or I420 at limited range, a VUI declaring that range
    ///    with the BT.709 primaries, transfer, and matrix the sRGB source and the conversion
    ///    carry, and the matching `high444` / `baseline` profile.
    /// 5. **Coding tools**: CABAC and the 8x8 transform are disabled, matching the low-latency
    ///    baseline profile — CAVLC entropy coding with no 8x8 DCT — for minimal encode cost.
    ///    Motion search is the uneven multi-hexagon one over 64 pixels in place of `ultrafast`'s
    ///    diamond over 16, which misses a scroll or a moved window wherever its starting
    ///    prediction is poor (a slice's first row, the edge of a still region) and codes the
    ///    shifted pixels as new: at 2560x1600 it took a scrolling full-screen change from 5.0 to
    ///    3.5 Mbit/s at the same PSNR for 0.14 ms more of encode, and a quarter of the screen from
    ///    5.0 to 4.4 for 0.09 ms, the search running only on the macroblocks `mb_info` leaves.
    /// 6. **Output**: repeated headers (SPS/PPS before each keyframe) and Annex-B framing, with
    ///    x264's own logging silenced.
    /// 7. **References**: a decoded picture buffer of `REFERENCE_FRAMES` (`i_dpb_size`), or of
    ///    `reference_frames` where the caller caps it (`video_reference_frames`), declaring
    ///    the lowest level up to 5.2 that holds them (`h264_reference_level`: 5.0 at 1080p, where
    ///    4.2 holds four), so `invalidate_reference` can leave a frame a client lost out of the
    ///    predictions with earlier frames still there to predict from, for a report up to eight
    ///    frames late (133 ms at 60 fps). Motion search keeps its single reference.
    /// 8. **`frame_num`**: x264 counts it in sixteen values for that buffer, and a loss covering
    ///    the frame where it wraps costs a key frame (`ReferenceWindow`), so the stream carries it
    ///    a byte wider (`WideFrameNum`): 4096 values, one such frame in 68 s at 60 fps.
    ///
    /// The `x264_encoder_open` call is serialized under `X264_OPEN_CLOSE_LOCK` because it mutates
    /// libx264 global state.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        width: i32,
        height: i32,
        crf: i32,
        is_i444: bool,
        fps: f64,
        threads: i32,
        cbr_mode: bool,
        bitrate_kbps: i32,
        vbv_kbit: i32,
        min_qp: i32,
        max_qp: i32,
    ) -> Option<Self> {
        Self::open(
            width,
            height,
            crf,
            is_i444,
            8,
            fps,
            threads,
            cbr_mode,
            bitrate_kbps,
            vbv_kbit,
            min_qp,
            max_qp,
            0,
            None,
        )
    }

    /// `new` at `bit_depth` bits per sample: 10 opens a High 10 session, or High 4:4:4
    /// Predictive at 10 bits, which reads its planes as 16-bit samples; its decoded picture
    /// buffer keeps at most `reference_frames`, 0 for the level's (`video_reference_frames`).
    #[allow(clippy::too_many_arguments)]
    pub fn with_depth(
        width: i32,
        height: i32,
        crf: i32,
        is_i444: bool,
        bit_depth: u32,
        fps: f64,
        threads: i32,
        cbr_mode: bool,
        bitrate_kbps: i32,
        vbv_kbit: i32,
        min_qp: i32,
        max_qp: i32,
        reference_frames: u32,
    ) -> Option<Self> {
        Self::open(
            width,
            height,
            crf,
            is_i444,
            bit_depth,
            fps,
            threads,
            cbr_mode,
            bitrate_kbps,
            vbv_kbit,
            min_qp,
            max_qp,
            reference_frames,
            None,
        )
    }

    /// Whether the linked libx264 opens a 10-bit session, which is a property of how the
    /// library was built, asked once of a session too small to cost anything.
    pub fn ten_bit() -> bool {
        static TEN_BIT: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *TEN_BIT.get_or_init(|| {
            Self::with_depth(64, 64, 25, false, 10, 30.0, 1, false, 0, 0, 0, 0, 0).is_some()
        })
    }

    /// `new`, with a constant-rate session's first frame given a budget of its own where `key`
    /// names one, `(budget_kbit, level_idc, dpb_frames)`: the rate is that budget a frame and the
    /// VBV buffer that budget, full, until `restore_rate`. The level and the decoded picture
    /// buffer are those of the session it replaces: the raised rate would lift the one, and a
    /// frame rate shed since that session opened could leave the other too short for the climb
    /// back, which opens no session again (`reconfigure_rate`).
    #[allow(clippy::too_many_arguments)]
    fn open(
        width: i32,
        height: i32,
        crf: i32,
        is_i444: bool,
        bit_depth: u32,
        fps: f64,
        threads: i32,
        cbr_mode: bool,
        bitrate_kbps: i32,
        vbv_kbit: i32,
        min_qp: i32,
        max_qp: i32,
        reference_frames: u32,
        key: Option<(i32, i32, u32)>,
    ) -> Option<Self> {
        unsafe {
            let mut param: codec_sys::x264::x264_param_t = std::mem::zeroed();
            let preset = CString::new("ultrafast").unwrap();
            let tune = CString::new("zerolatency").unwrap();

            if codec_sys::x264::x264_param_default_preset(
                &mut param,
                preset.as_ptr(),
                tune.as_ptr(),
            ) < 0
            {
                return None;
            }

            let frame_rate = x264_frame_rate(fps);
            param.i_width = width;
            param.i_height = height;
            param.i_fps_num = frame_rate.num;
            param.i_fps_den = frame_rate.den;
            param.i_keyint_max = codec_sys::x264::X264_KEYINT_MAX_INFINITE as i32;
            param.i_scenecut_threshold = 0;
            let bitrate_bps = if cbr_mode {
                bitrate_kbps.saturating_abs() as u64 * 1000
            } else {
                0
            };
            let dpb = key.map_or_else(
                || {
                    x264_dpb_frames(
                        width as u32,
                        height as u32,
                        frame_rate.ceil(),
                        bitrate_bps,
                        reference_frames,
                    )
                },
                |(_, _, frames)| frames,
            );
            param.i_dpb_size = dpb as i32;
            if cbr_mode {
                let bk = bitrate_kbps.saturating_abs();
                param.rc.i_rc_method = codec_sys::x264::X264_RC_ABR as i32;
                param.rc.i_bitrate = bk;
                param.rc.i_vbv_max_bitrate = bk;
                param.rc.i_vbv_buffer_size = vbv_kbit.max(1);
                if let Some((budget, level, _)) = key {
                    let rate = ((f64::from(budget) * frame_rate.fps()) as i32).max(bk);
                    param.rc.i_bitrate = rate;
                    param.rc.i_vbv_max_bitrate = rate;
                    param.rc.i_vbv_buffer_size = budget.max(1);
                    param.rc.f_vbv_buffer_init = 1.0;
                    param.i_level_idc = level;
                }
                param.rc.b_filler = 0;
                if min_qp > 0 {
                    param.rc.i_qp_min = min_qp.min(51) + qp_offset(bit_depth);
                }
                param.rc.i_qp_max =
                    if max_qp > 0 { max_qp.min(51) } else { 51 } + qp_offset(bit_depth);
            } else {
                param.rc.i_rc_method = codec_sys::x264::X264_RC_CRF as i32;
                param.rc.f_rf_constant = crf as f32;
            }
            let depth_flag = if bit_depth > 8 {
                codec_sys::x264::X264_CSP_HIGH_DEPTH
            } else {
                0
            };
            param.i_csp = (if is_i444 {
                codec_sys::x264::X264_CSP_I444
            } else {
                codec_sys::x264::X264_CSP_I420
            } | depth_flag) as i32;
            param.i_bitdepth = bit_depth as i32;
            param.vui.b_fullrange = if is_i444 { 1 } else { 0 };
            param.vui.i_colorprim = 1;
            param.vui.i_transfer = 1;
            param.vui.i_colmatrix = 1;

            let profile = CString::new(match (is_i444, bit_depth > 8) {
                (true, _) => "high444",
                (false, true) => "high10",
                (false, false) => "baseline",
            })
            .unwrap();
            codec_sys::x264::x264_param_apply_profile(&mut param, profile.as_ptr());
            // A patched x264 applies the per-block offsets as given (`patches/x264`). An
            // unpatched one ignores them under `ultrafast`, which turns adaptive quantization
            // off: the ledger's refinement then did nothing, and a capped CRF's refresh coded its
            // waiting blocks too, 9 times past the peak's room. Adaptive quantization at a
            // strength next to none applies them as given there, for its variance pass (some 4
            // to 6 percent of a 720p encode); its strength of zero would turn it off again.
            #[cfg(x264_qp_offsets)]
            {
                param.rc.b_qp_offsets = 1;
            }
            #[cfg(not(x264_qp_offsets))]
            {
                param.rc.i_aq_mode = codec_sys::x264::X264_AQ_VARIANCE as i32;
                param.rc.f_aq_strength = 1e-3;
            }
            param.analyse.b_mb_info = 1;
            param.analyse.i_me_method = codec_sys::x264::X264_ME_UMH as i32;
            param.analyse.i_me_range = ME_RANGE.get();

            param.i_threads = threads;
            param.b_repeat_headers = 1;
            param.b_annexb = 1;
            param.i_log_level = codec_sys::x264::X264_LOG_NONE;

            let encoder = {
                let _guard = X264_OPEN_CLOSE_LOCK
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                codec_sys::x264::x264_encoder_open(&mut param)
            };
            if encoder.is_null() {
                None
            } else {
                codec_sys::x264::x264_encoder_parameters(encoder, &mut param);
                Some(Self {
                    encoder,
                    width,
                    height,
                    current_crf: crf,
                    is_i444,
                    bit_depth,
                    is_cbr: cbr_mode,
                    current_bitrate: bitrate_kbps.saturating_abs(),
                    current_vbv: if cbr_mode { vbv_kbit } else { 0 },
                    current_fps: frame_rate,
                    open_fps: frame_rate,
                    level_idc: param.i_level_idc,
                    threads,
                    min_qp,
                    max_qp,
                    references: ReferenceWindow::new(dpb),
                    reference_frames,
                    last_reference: Reference::Untracked,
                    frame_num: WideFrameNum::default(),
                    current_min_qp: min_qp,
                    held_qp: None,
                    last_qp: None,
                    rf_constant: f64::from(param.rc.f_rf_constant),
                    staged: None,
                    peak: (!cbr_mode && vbv_kbit > 0 && bitrate_kbps != 0).then(|| {
                        PeakOffset::new(bitrate_kbps.saturating_abs(), vbv_kbit, frame_rate.fps())
                    }),
                    open_qp_max: param.rc.i_qp_max,
                    coded: None,
                    last_capped: false,
                    bound_once: false,
                    last_key: None,
                    #[cfg(test)]
                    encodes: 0,
                    base_me_range: param.analyse.i_me_range,
                    current_me_range: param.analyse.i_me_range,
                    adaptive_me: AdaptiveMeRange::new(
                        width,
                        height,
                        param.analyse.i_me_range,
                        ADAPTIVE_ME_NARROW.get(),
                    ),
                    quant_offsets: Vec::new(),
                    mb_info: Vec::new(),
                    held_input: None,
                })
            }
        }
    }

    /// Retune the constant-quality CRF on the running encoder, so a quality change costs a
    /// parameter push rather than tearing down and rebuilding the session (a rebuild would force an
    /// IDR and drop encoder state).
    ///
    /// It is a no-op in CBR mode, where rate is bitrate-controlled and CRF simply does not apply, and
    /// a no-op when the value is unchanged — the tracked `current_crf` is what makes that cheap
    /// early-out possible. Otherwise it reads the encoder's live parameters, overwrites
    /// `f_rf_constant`, and pushes the change via `x264_encoder_reconfig`, advancing the tracked CRF
    /// only once the reconfig has actually succeeded so the mirror never drifts from the encoder.
    pub fn reconfigure_crf(&mut self, new_crf: i32) {
        if self.is_cbr || self.current_crf == new_crf {
            return;
        }
        let offset = self.peak.map_or(0.0, |p| p.offset);
        if self.set_rate_factor(new_crf, offset) {
            self.current_crf = new_crf;
        }
    }

    /// The parameters a reconfigure starts from: those staged for the next frame where a
    /// reconfigure since the last frame staged some, else the session's own.
    /// `x264_encoder_reconfig` stages a change on top of the parameters in force, and
    /// `x264_encoder_parameters` reads those in force until a frame takes the change, so a second
    /// reconfigure before the next frame, started from the session's, would stage the first one's
    /// fields back: a cleanup's larger VBV, staged and then overwritten by the floor lifted beside
    /// it, stood unapplied while the tracked rate said it had been.
    fn params(&self) -> codec_sys::x264::x264_param_t {
        if let Some(staged) = self.staged {
            return staged;
        }
        unsafe {
            let mut param: codec_sys::x264::x264_param_t = std::mem::zeroed();
            codec_sys::x264::x264_encoder_parameters(self.encoder, &mut param);
            param
        }
    }

    /// Retune UMH motion search range live via `x264_encoder_reconfig`, capped at the session's
    /// open-time `base_me_range`.
    fn reconfigure_me_range(&mut self, range: i32) {
        let range = range.clamp(4, self.base_me_range);
        if self.current_me_range == range {
            return;
        }
        let mut param = self.params();
        param.analyse.i_me_range = range;
        if self.reconfig(&mut param) {
            self.current_me_range = range;
        }
    }

    /// Stage `param` for the next frame (`params`); true where x264 took it.
    fn reconfig(&mut self, param: &mut codec_sys::x264::x264_param_t) -> bool {
        let taken = unsafe { codec_sys::x264::x264_encoder_reconfig(self.encoder, param) == 0 };
        if taken {
            self.staged = Some(*param);
        }
        taken
    }

    /// Put the rate factor at `crf` plus a peak's `offset`, the quantizer ceiling at 51 while an
    /// offset holds and at the session's own otherwise; true where x264 took it.
    fn set_rate_factor(&mut self, crf: i32, offset: f64) -> bool {
        let mut param = self.params();
        param.rc.f_rf_constant = (f64::from(crf) + offset) as f32;
        param.rc.i_qp_max = if offset > 0.0 {
            51 + qp_offset(self.bit_depth)
        } else {
            self.open_qp_max
        };
        let taken = self.reconfig(&mut param);
        if taken {
            self.rf_constant = f64::from(param.rc.f_rf_constant);
        }
        taken
    }

    /// Retune bitrate/VBV (CBR, or a capped CRF's peak) and/or frame rate to match the live settings,
    /// structured to be called unconditionally every frame so the caller need not track what
    /// changed itself.
    ///
    /// Because `encode_cpu` fires it on every frame, it first computes the would-be values and bails
    /// before touching the encoder when neither the bitrate/VBV nor the frame rate differs from
    /// what is live — that self-gating keeps a per-frame call nearly free.
    ///
    /// `x264_encoder_reconfig` does not apply `i_fps_*`, and the CBR/VBV per-frame budget is
    /// `bitrate / fps`, so a CBR session takes a new frame rate, a new bitrate and a new VBV live
    /// as the bitrate that leaves a frame its budget (`told_kbps`): congestion control climbs back
    /// to the configured frame rate a step a second, and a key frame at each would go out on a
    /// link that is short already. A frame rate past what the declared level admits, its bitrate
    /// counted (`level_admits`), reopens the encoder, since a decoder learns a level only from a
    /// sequence header, and so does any at a constant quality, where x264 codes a frame the
    /// coarser the shorter it stands. The reopen carries the new bitrate/VBV too, and a fresh
    /// session emits an IDR on its first frame; a failed reopen keeps the working session instead
    /// of nulling the handle. A CRF session's peak, set, moved, or lifted, never reaches x264
    /// (`follow_peak`). The tracked mirror advances only on success so it cannot drift from the
    /// encoder's real state.
    pub fn reconfigure_rate(&mut self, bitrate_kbps: i32, vbv_kbit: i32, fps: f64) {
        let bk = bitrate_kbps.saturating_abs();
        let new_fps = x264_frame_rate(fps);
        if !self.is_cbr {
            self.follow_peak(bk, vbv_kbit, new_fps.fps());
        }
        let rate_changed =
            self.is_cbr && (self.current_bitrate != bk || self.current_vbv != vbv_kbit);
        let fps_changed = self.current_fps != new_fps;
        if !rate_changed && !fps_changed {
            return;
        }
        let live = self.is_cbr && (!fps_changed || self.level_admits(bk, new_fps));
        let told = if live {
            self.told_kbps(bk, new_fps)
        } else {
            None
        };
        let Some(told) = told else {
            if let Some(fresh) = H264EncoderWrapper::with_depth(
                self.width,
                self.height,
                self.current_crf,
                self.is_i444,
                self.bit_depth,
                new_fps.fps(),
                self.threads,
                self.is_cbr,
                bk,
                vbv_kbit,
                self.min_qp,
                self.max_qp,
                self.reference_frames,
            ) {
                // The bucket carries over to the key frame that opens it.
                let peak = self.peak;
                *self = fresh;
                if let (Some(fresh), Some(peak)) = (self.peak.as_mut(), peak) {
                    fresh.fill = peak.fill;
                }
            }
            return;
        };
        let mut param = self.params();
        param.rc.i_bitrate = told;
        param.rc.i_vbv_max_bitrate = told;
        param.rc.i_vbv_buffer_size = vbv_kbit.max(1);
        if self.reconfig(&mut param) {
            self.current_bitrate = bk;
            self.current_vbv = vbv_kbit;
            self.current_fps = new_fps;
        }
    }

    /// The bitrate x264 is told for a constant rate of `kbps` at `fps`. x264 budgets a frame, and
    /// fills its buffer after one, by the bitrate over the frame rate it was opened at, and a
    /// constant rate reads the two only as that quotient, so the bitrate it is told is higher by
    /// as much as the frames come slower. `None` past the most x264 takes, and under 50 kbit/s,
    /// where rounding to a whole kbit/s could miss it by over a percent.
    fn told_kbps(&self, kbps: i32, fps: FrameRate) -> Option<i32> {
        if fps == self.open_fps {
            return Some(kbps);
        }
        let told = f64::from(kbps) * self.open_fps.fps() / fps.fps();
        (50.0..=2_000_000.0)
            .contains(&told)
            .then_some(told.round() as i32)
    }

    /// Whether the level the stream declared admits its pictures at `fps` and `kbps`, by x264's
    /// own table.
    fn level_admits(&self, kbps: i32, fps: FrameRate) -> bool {
        let macroblocks = |side: i32| i64::from(side.unsigned_abs().div_ceil(16));
        let frame = macroblocks(self.width) * macroblocks(self.height);
        // The table has the Baseline profile's bitrates, which High 10 and High 4:4:4 multiply.
        let profile = match (self.is_i444, self.bit_depth > 8) {
            (true, _) => 4,
            (false, true) => 3,
            (false, false) => 1,
        };
        (0..)
            // SAFETY: `x264_levels` is a static array that an entry of level 0 ends, and
            // `take_while` asks for no entry past that one.
            .map(|i| unsafe { &*codec_sys::x264::x264_levels.as_ptr().add(i) })
            .take_while(|level| level.level_idc != 0)
            .find(|level| i32::from(level.level_idc) == self.level_idc)
            .is_some_and(|level| {
                i64::from(kbps) <= i64::from(level.bitrate) * profile
                    && frame * i64::from(fps.num) <= i64::from(level.mbps) * i64::from(fps.den)
            })
    }

    /// The frame the last encoded frame predicted from.
    pub fn last_reference(&self) -> Reference {
        self.last_reference
    }

    /// The mean quantizer the rate control last coded a frame's rows at, held frames aside.
    pub fn last_qp(&self) -> Option<u32> {
        self.last_qp
    }

    /// Whether the peak of a capped CRF session binds it: the rate factor stands above the
    /// session's own (`PeakOffset`).
    pub fn peak_bound(&self) -> bool {
        self.peak.is_some_and(|p| p.offset > 0.0)
    }

    /// Whether the session runs its CRF under a peak (`PeakOffset`).
    pub fn capped(&self) -> bool {
        self.peak.is_some()
    }

    /// A tick that codes no frame, under the live `settings`: the peak follows them and its
    /// bucket drains as for an empty frame, the rate factor stepping back toward the session's
    /// own, so a still screen lets the peak go.
    pub fn idle(&mut self, settings: &CaptureSettings) {
        if !self.is_cbr {
            let (bitrate, vbv) = rate_control(settings);
            self.follow_peak(bitrate, vbv, x264_frame_rate(settings.target_fps).fps());
        }
        if self.peak.is_some() {
            self.fold_frame(Coded {
                bits: 0.0,
                qp: self.rf_constant,
                key: false,
                held: false,
            });
        }
    }

    /// Whether the last frame was coded coarser than the session's rate factor for its peak:
    /// under a raised rate factor, or a key frame coded again within the bucket (`fit_key`).
    pub fn coded_capped(&self) -> bool {
        self.last_capped
    }

    /// Code the next frame as a refresh of coarse blocks (`ledger::BlockLedger::refresh_keyed`):
    /// held at quantizer `qp` where one is named, the macroblocks `now` names `finer` steps finer
    /// (`X264_REFRESH_FINER`), the ones of them a key frame left coarse (`key`) `key_finer`
    /// steps finer, and the ones `wait` names past the coarsest quantizer, where x264 codes a
    /// block its reference holds (`constant_blocks`) as a skip.
    #[allow(clippy::too_many_arguments)]
    pub fn refresh_blocks(
        &mut self,
        qp: Option<i32>,
        now: &crate::ledger::BlockPlan,
        finer: f32,
        key: &crate::ledger::BlockPlan,
        key_finer: f32,
        wait: &crate::ledger::BlockPlan,
    ) {
        if let Some(qp) = qp {
            self.hold_quantizer(qp);
        }
        let cols = (self.width as usize).div_ceil(16);
        let rows = (self.height as usize).div_ceil(16);
        self.quant_offsets.clear();
        self.quant_offsets.extend((0..rows).flat_map(|row| {
            (0..cols).map(move |col| {
                if key.refines(col, row) {
                    -key_finer
                } else if now.refines(col, row) {
                    -finer
                } else if wait.refines(col, row) {
                    51.0
                } else {
                    0.0
                }
            })
        }));
    }

    /// Cap a CRF session at a peak of `bitrate_kbps` with a buffer of `vbv_kbit`, or lift its cap
    /// where either is 0, live and outside x264 (`PeakOffset`).
    fn follow_peak(&mut self, bitrate_kbps: i32, vbv_kbit: i32, fps: f64) {
        self.current_bitrate = bitrate_kbps;
        match (self.peak.as_mut(), vbv_kbit > 0 && bitrate_kbps > 0) {
            (Some(peak), true) => peak.follow(bitrate_kbps, vbv_kbit, fps),
            (None, true) => self.peak = Some(PeakOffset::new(bitrate_kbps, vbv_kbit, fps)),
            (Some(peak), false) => {
                let bound = peak.offset > 0.0;
                self.peak = None;
                if bound {
                    self.set_rate_factor(self.current_crf, 0.0);
                }
            }
            (None, false) => {}
        }
    }

    /// Move the floor of a constant-rate session's quantizer live, `min_qp` on the H.264 scale
    /// and 0 for x264's own, through `x264_encoder_reconfig` with the bounds the carried patch
    /// lets it take. A floor at the paint-over quality while the screen moves holds the rate
    /// control from spending a generous budget on coding motion finer than the still picture
    /// it leaves (a 1440p scroll at 30 Mbit/s: 22.3 Mbit/s at 57 dB against 13.5 at 46 dB),
    /// lifted while a still screen is cleaned up, which then reaches what the rate control
    /// gives it; the blocks a moving frame refines code below the floor, as the patch keeps
    /// the caller's offsets. An x264 without the patches keeps the bounds it opened with.
    pub fn reconfigure_floor(&mut self, min_qp: i32) {
        if !self.is_cbr || min_qp == self.current_min_qp {
            return;
        }
        let mut param = self.params();
        param.rc.i_qp_min = if min_qp > 0 {
            min_qp.min(51) + qp_offset(self.bit_depth)
        } else {
            0
        };
        if self.reconfig(&mut param) {
            self.current_min_qp = min_qp;
        }
    }

    /// Encode the next frame at quantizer `qp` whatever the rate control, leaving the session's
    /// own for the frame after: x264's per-picture forced quantizer.
    ///
    /// Under a constant rate x264's row-level VBV control moves a forced quantizer back toward
    /// the rate control's own for the frame, so a held key frame there, a fresh start for the
    /// decoder anyway, starts a fresh session (`open_for_held_key`) whose rate control plans that
    /// frame with `HELD_KEY_BUDGET_S` of the target, which also bounds its size, and takes the
    /// session's own rate back for the frame after.
    pub fn hold_quantizer(&mut self, qp: i32) {
        self.held_qp = Some(qp.clamp(0, 51));
    }

    /// Replace the session with one whose first frame, the held key frame about to be encoded,
    /// has the budget of `HELD_KEY_BUDGET_S` of the target; true where it opened, and
    /// `restore_rate` is owed after the frame.
    fn open_for_held_key(&mut self) -> bool {
        let running = self.params();
        let budget = (f64::from(self.current_bitrate) * super::HELD_KEY_BUDGET_S).round() as i32;
        let fresh = Self::open(
            self.width,
            self.height,
            self.current_crf,
            self.is_i444,
            self.bit_depth,
            self.current_fps.fps(),
            self.threads,
            self.is_cbr,
            self.current_bitrate,
            self.current_vbv,
            self.min_qp,
            self.max_qp,
            self.reference_frames,
            Some((budget, running.i_level_idc, running.i_dpb_size as u32)),
        );
        let Some(mut fresh) = fresh else { return false };
        fresh.held_qp = self.held_qp;
        *self = fresh;
        true
    }

    /// Code the macroblocks of the next frame that `plan` refines `offset` quantizer steps off
    /// the frame's own, and the rest at it: the ledger's refinement of blocks that held still
    /// while others move (`ledger`). The plan's blocks are the macroblocks of this session's
    /// picture.
    pub fn refine_blocks(&mut self, plan: &crate::ledger::BlockPlan, offset: f32) {
        let cols = (self.width as usize).div_ceil(16);
        let rows = (self.height as usize).div_ceil(16);
        self.quant_offsets.clear();
        self.quant_offsets.extend((0..rows).flat_map(|row| {
            (0..cols).map(move |col| if plan.refines(col, row) { offset } else { 0.0 })
        }));
    }

    /// Mark the macroblocks of the next frame that did not change since the frame before
    /// (`unchanged`, in raster order), which x264 codes as skips without analysing them where
    /// its reference holds them at the frame's quantizer or finer.
    pub fn constant_blocks(&mut self, unchanged: impl Iterator<Item = bool>) {
        self.mb_info.clear();
        self.mb_info.extend(unchanged.map(|c| {
            if c {
                codec_sys::x264::X264_MBINFO_CONSTANT as u8
            } else {
                0
            }
        }));
    }

    /// Put the session's own rate and VBV buffer back after a held key frame, which opened a
    /// session at its frame rate (`open_for_held_key`).
    fn restore_rate(&mut self) {
        let mut param = self.params();
        param.rc.i_bitrate = self.current_bitrate;
        param.rc.i_vbv_max_bitrate = self.current_bitrate;
        param.rc.i_vbv_buffer_size = self.current_vbv.max(1);
        self.reconfig(&mut param);
    }

    /// Take a frame just coded into a capped CRF's peak, and move the rate factor where the
    /// peak says to.
    fn fold_frame(&mut self, frame: Coded) {
        let max_offset = 51.0 - f64::from(self.current_crf);
        let Some(peak) = self.peak.as_mut() else {
            return;
        };
        let was = peak.offset;
        let offset = peak.note(frame.bits, !frame.key && !frame.held, max_offset);
        if offset != was {
            self.set_rate_factor(self.current_crf, offset);
        }
    }

    /// Leave frame `frame_id` and every frame after it out of the predictions. False when x264
    /// refuses, and the caller codes a key frame instead.
    pub fn invalidate_reference(&mut self, frame_id: u16) -> bool {
        match self.references.invalidate(frame_id) {
            Invalidation::Forget(pts) => unsafe {
                codec_sys::x264::x264_encoder_invalidate_reference(self.encoder, pts as i64) == 0
            },
            Invalidation::KeyFrame | Invalidation::Ignored => true,
        }
    }

    /// Encode one YUV frame into H.264 and frame it for the wire, reporting whether the
    /// encoder actually emitted a bitstream this call.
    ///
    /// The boolean return is load-bearing: `x264_encoder_encode` can legitimately produce nothing on
    /// a given call, and the caller must forward a frame only when real bytes exist — never an empty
    /// or header-only packet. Framing is conditional because the transport needs the pipeline's small
    /// wire header to route the frame, while `omit_headers` consumers take the bare Annex-B
    /// elementary stream.
    ///
    /// 1. **Picture setup**: wraps the borrowed Y/U/V planes and their strides in an
    ///    `x264_picture_t` with the encoder's CSP, stamps the presentation timestamp with the
    ///    session's count of encoded frames (the one an invalidation names), and requests an IDR
    ///    when `force_idr` is set or no reference is left to predict from (otherwise
    ///    `X264_TYPE_AUTO`).
    /// 2. **Encode**: calls `x264_encoder_encode`; a non-positive returned size means no frame was
    ///    emitted this call, so the function returns `false` without writing output.
    /// 3. **Framing**: `output_buf` is cleared and refilled. Unless `omit_headers` is set, the wire
    ///    header is prepended with a frame kind read from the *actual* output picture type rather
    ///    than from `force_idr`, because the encoder may not honor a keyframe request and the
    ///    client keys its decode-recovery on the kind it truly received. With `omit_headers` the
    ///    output is bare Annex-B.
    /// 4. **Payload**: every NAL payload is appended to `output_buf` after the optional header,
    ///    its `frame_num` widened (`WideFrameNum`), so the bytes past the wire header are always a
    ///    contiguous Annex-B access unit.
    #[allow(clippy::too_many_arguments)]
    pub fn encode_with_headers(
        &mut self,
        y: &[u8],
        u: &[u8],
        v: &[u8],
        y_stride: i32,
        u_stride: i32,
        v_stride: i32,
        frame_id: u16,
        force_idr: bool,
        omit_headers: bool,
        output_buf: &mut Vec<u8>,
    ) -> bool {
        self.encode_input(
            Input::Planar {
                planes: [y, u, v],
                strides: [y_stride, u_stride, v_stride],
            },
            frame_id,
            force_idr,
            omit_headers,
            output_buf,
        )
    }

    /// `encode_with_headers` for an 8-bit 4:2:0 session's NV12 picture, which x264 encodes in
    /// place where it is laid out for it: x264 reads it through the next encode, which takes it
    /// as the previous input, so it is left unchanged until that encode returns or until
    /// `release_input` (`held_input`).
    pub fn encode_nv12_with_headers(
        &mut self,
        planes: &Nv12Planes,
        frame_id: u16,
        force_idr: bool,
        omit_headers: bool,
        output_buf: &mut Vec<u8>,
    ) -> bool {
        self.encode_input(
            Input::Nv12(planes),
            frame_id,
            force_idr,
            omit_headers,
            output_buf,
        )
    }

    /// The picture x264 still reads, as the previous input, after its last encode returned: the
    /// [`Nv12Planes::id`] of the last one it was handed in place, `None` where the last encode
    /// copied its picture.
    pub fn held_input(&self) -> Option<*const u8> {
        self.held_input
    }

    /// Stop x264 reading the picture it holds (`held_input`), so its buffers can change.
    pub fn release_input(&mut self) {
        // Only a patched x264 holds an input (`x264_in_place`); an unpatched one copied it.
        #[cfg(x264_in_place)]
        unsafe {
            codec_sys::x264::x264_encoder_release_input(self.encoder)
        };
        self.held_input = None;
    }

    fn encode_input(
        &mut self,
        input: Input<'_>,
        frame_id: u16,
        force_idr: bool,
        omit_headers: bool,
        output_buf: &mut Vec<u8>,
    ) -> bool {
        let key_budget =
            self.is_cbr && force_idr && self.held_qp.is_some() && self.open_for_held_key();
        self.last_capped = self.peak_bound();
        if force_idr {
            self.references
                .owe_key(crate::report::KeyFrameCause::Requested);
        }
        let key = force_idr || !self.references.has_reference();
        let aimed = (key && self.held_qp.is_none())
            .then(|| self.aim_key())
            .flatten();
        if let Some(q) = aimed {
            self.held_qp = Some(q as i32);
        }
        let rf = self.rf_constant;
        let mut coded = self.encode_picture(input, frame_id, force_idr, omit_headers, output_buf);
        if key_budget {
            self.restore_rate();
        }
        // The key frame's first attempt, as the rate factor coded it or as it was aimed.
        if let Some(frame) = self.coded.filter(|c| c.key) {
            self.last_key = Some(LastKey {
                bits: frame.bits,
                qp: frame.qp,
                rf,
                held: aimed.is_some(),
            });
        }
        let mut held = aimed;
        if coded && aimed.is_none() {
            (coded, held) = self.fit_key(input, frame_id, omit_headers, output_buf);
        }
        if let (Some(q), Some(peak)) = (held, self.peak.as_mut()) {
            // The rate factor stands at the key frame's quantizer from here, so the frames after
            // it refine the picture as the peak lets them rather than code it again whole.
            self.last_capped = true;
            let crf = f64::from(self.current_crf);
            let offset = (q - crf).clamp(peak.offset, (51.0 - crf).max(0.0));
            if offset != peak.offset {
                peak.offset = offset;
                self.set_rate_factor(self.current_crf, offset);
            }
        }
        self.bound_once |= self.last_capped;
        if let Some(frame) = self.coded.take() {
            self.fold_frame(frame);
        }
        coded
    }

    /// Whether the bucket of a capped CRF's peak has room in one frame for a cleanup at rate
    /// factor `crf` (`encode_cpu_from`): for as much as the last key frame's first attempt
    /// (`LastKey`) would come to at it, a cleanup of a still page coding much of it again, and
    /// after a refresh held at a quantizer all of it. True uncapped, on a session no peak has
    /// bound, which codes as an uncapped one, or before a key frame.
    pub fn holds_cleanup(&self, crf: i32) -> bool {
        let (Some(peak), Some(last)) = (self.peak.filter(|_| self.bound_once), self.last_key)
        else {
            return true;
        };
        let from = if last.held { last.qp } else { last.rf };
        last.bits * 2f64.powf((from - f64::from(crf)) / KEY_STEPS) <= peak.room()
    }

    /// The quantizer a capped CRF's key frame is held at from the start, where the last key
    /// frame's first attempt (`LastKey`) says one at the rate factor now would overflow the room
    /// the bucket has left: aimed at half that room, at `KEY_STEPS` quantizer steps a halving
    /// (`PeakOffset`), one encode. `None` where it would fit, or where no key frame came before,
    /// whose first attempt `fit_key` measures instead.
    fn aim_key(&self) -> Option<f64> {
        let room = self.peak?.room().max(1.0);
        let last = self.last_key?;
        // What the last key frame would have come to at the rate factor now: from the rate factor
        // it was coded under, or from the quantizer it was held at.
        let from = if last.held { last.qp } else { last.rf };
        let expected = last.bits * 2f64.powf((from - self.rf_constant) / KEY_STEPS);
        (expected > room).then(|| {
            (last.qp + KEY_STEPS * (2.0 * last.bits / room).log2())
                .ceil()
                .min(51.0)
        })
    }

    /// Code a capped CRF's key frame that overflows the room its peak has left once more, held at
    /// a quantizer aimed at half that room from the first attempt's size, at `KEY_STEPS`
    /// quantizer steps a halving (`PeakOffset`); the second attempt is the one that goes out,
    /// overflowing or not, so a key frame costs at most two encodes. Returns whether the frame
    /// coded, and the quantizer it was held at where it was coded again.
    fn fit_key(
        &mut self,
        input: Input<'_>,
        frame_id: u16,
        omit_headers: bool,
        output_buf: &mut Vec<u8>,
    ) -> (bool, Option<f64>) {
        let Some(room) = self.peak.map(|p| p.room().max(1.0)) else {
            return (true, None);
        };
        let Some(first) = self.coded.filter(|c| c.key && c.bits > room && c.qp < 51.0) else {
            return (true, None);
        };
        let q = (first.qp + KEY_STEPS * (2.0 * first.bits / room).log2())
            .ceil()
            .min(51.0);
        self.held_qp = Some(q as i32);
        let coded = self.encode_picture(input, frame_id, true, omit_headers, output_buf);
        (coded, Some(q))
    }

    /// `encode_input` past the choice of session.
    fn encode_picture(
        &mut self,
        input: Input<'_>,
        frame_id: u16,
        force_idr: bool,
        omit_headers: bool,
        output_buf: &mut Vec<u8>,
    ) -> bool {
        #[cfg(test)]
        {
            self.encodes += 1;
        }
        unsafe {
            let mut pic_in: codec_sys::x264::x264_picture_t = std::mem::zeroed();
            codec_sys::x264::x264_picture_init(&mut pic_in);

            self.held_input = None;
            self.coded = None;
            match input {
                Input::Planar { planes, strides } => {
                    pic_in.img.i_csp = (if self.is_i444 {
                        codec_sys::x264::X264_CSP_I444
                    } else {
                        codec_sys::x264::X264_CSP_I420
                    } | if self.bit_depth > 8 {
                        codec_sys::x264::X264_CSP_HIGH_DEPTH
                    } else {
                        0
                    }) as i32;
                    pic_in.img.i_plane = 3;
                    for p in 0..3 {
                        pic_in.img.plane[p] = planes[p].as_ptr() as *mut u8;
                        pic_in.img.i_stride[p] = strides[p];
                    }
                }
                Input::Nv12(nv12) => {
                    // A picture is laid out in place only where the linked x264 named a layout.
                    #[cfg(x264_in_place)]
                    let in_place = if nv12.in_place {
                        codec_sys::x264::X264_CSP_IN_PLACE
                    } else {
                        0
                    };
                    #[cfg(not(x264_in_place))]
                    let in_place = 0;
                    pic_in.img.i_csp = (codec_sys::x264::X264_CSP_NV12 | in_place) as i32;
                    pic_in.img.i_plane = 2;
                    let (y, uv) = nv12.planes();
                    pic_in.img.plane[0] = y.as_ptr() as *mut u8;
                    pic_in.img.plane[1] = uv.as_ptr() as *mut u8;
                    pic_in.img.i_stride[0] = nv12.stride[0] as i32;
                    pic_in.img.i_stride[1] = nv12.stride[1] as i32;
                    self.held_input = nv12.in_place.then(|| nv12.id());
                }
            }
            pic_in.i_pts = self.references.next_pts() as i64;
            let is_idr = force_idr || !self.references.has_reference();
            pic_in.i_type = if is_idr {
                codec_sys::x264::X264_TYPE_IDR
            } else {
                codec_sys::x264::X264_TYPE_AUTO
            } as i32;
            if self.adaptive_me.is_enabled() {
                let y_view = match input {
                    Input::Planar { planes, strides } => {
                        usize::try_from(strides[0]).ok().map(|s| (planes[0], s))
                    }
                    Input::Nv12(nv12) => Some((nv12.planes().0, nv12.stride[0])),
                };
                let chosen = match y_view {
                    Some((y_plane, stride)) => self.adaptive_me.classify(&LumaFrame {
                        y_plane,
                        stride,
                        bit_depth: self.bit_depth,
                        mb_info: &self.mb_info,
                        is_idr,
                    }),
                    None => self.base_me_range,
                };
                self.reconfigure_me_range(chosen);
            }
            let held = self.held_qp.take();
            let offset = qp_offset(self.bit_depth);
            pic_in.i_qpplus1 =
                held.map_or(codec_sys::x264::X264_QP_AUTO as i32, |q| q + offset + 1);
            // x264 reads the offsets as the frame is submitted, within this call.
            if !self.quant_offsets.is_empty() {
                pic_in.prop.quant_offsets = self.quant_offsets.as_mut_ptr();
            }
            let blocks = (self.width as usize).div_ceil(16) * (self.height as usize).div_ceil(16);
            if self.mb_info.len() == blocks {
                pic_in.prop.mb_info = self.mb_info.as_mut_ptr();
            }

            let mut pic_out: codec_sys::x264::x264_picture_t = std::mem::zeroed();
            let mut nals: *mut codec_sys::x264::x264_nal_t = ptr::null_mut();
            let mut i_nals: i32 = 0;

            // The frame takes what was staged for it, and the session's parameters are those.
            self.staged = None;
            let frame_size = codec_sys::x264::x264_encoder_encode(
                self.encoder,
                &mut nals,
                &mut i_nals,
                &mut pic_in,
                &mut pic_out,
            );
            self.quant_offsets.clear();

            if frame_size > 0 {
                // x264 says the quantizer it planned the frame at, while its row-level control
                // codes the rows that would overrun the buffer coarser, up to 51: on a still screen
                // the plan falls to the paint-over quantizer and below with the rows still coarse.
                // `f_crf_avg` is the rate factor plus the rows' mean less the pre-VBV quantizer,
                // which the plan stands in for (never under it, so the mean never reads finer).
                if held.is_none() {
                    self.last_qp = (pic_out.i_qpplus1 > 0).then(|| {
                        let planned = f64::from(pic_out.i_qpplus1 - 1);
                        let coded = planned + pic_out.prop.f_crf_avg - self.rf_constant;
                        (coded.round() as i32 - offset).clamp(0, 51) as u32
                    });
                }
                let frame_type = if pic_out.i_type == codec_sys::x264::X264_TYPE_IDR as i32 {
                    FRAME_KEY
                } else if pic_out.i_type == codec_sys::x264::X264_TYPE_I as i32 {
                    FRAME_INTRA
                } else {
                    FRAME_DELTA
                };
                self.coded = Some(Coded {
                    bits: f64::from(frame_size) * 8.0,
                    qp: f64::from(pic_out.i_qpplus1 - 1 - offset),
                    key: frame_type == FRAME_KEY,
                    held: held.is_some(),
                });
                self.last_reference = self.references.record(frame_id, frame_type != FRAME_DELTA);
                output_buf.clear();
                output_buf.reserve(super::codec::VIDEO_HEADER_LEN + frame_size as usize);
                if !omit_headers {
                    push_video_header(
                        output_buf,
                        Codec::H264,
                        frame_type,
                        frame_id,
                        0,
                        self.width as u16,
                        self.height as u16,
                        self.last_reference,
                    );
                }

                let nal_slice = std::slice::from_raw_parts(nals, i_nals as usize);
                let mut widened = true;
                for nal in nal_slice {
                    let payload = std::slice::from_raw_parts(nal.p_payload, nal.i_payload as usize);
                    widened &= self.frame_num.push(payload, output_buf);
                }
                if !widened {
                    // Its slices no longer match the set they went out under, so the next frame
                    // is a key frame.
                    self.references.reset();
                }
                if frame_type == FRAME_KEY {
                    let stream = &output_buf[if omit_headers {
                        0
                    } else {
                        super::codec::VIDEO_HEADER_LEN
                    }..];
                    self.references
                        .set_frame_num_range(h264_frame_num_range(stream).unwrap_or(0));
                }
                return true;
            }
        }
        false
    }
}

/// Everything one region of the frame must remember between frames: its reused buffers, its own
/// live encoder, and the motion / paint-over / damage bookkeeping that drives its send decision.
///
/// A region is a JPEG stripe, the whole frame of a software H.264 session, or the frame of a
/// full-frame session (`pipeline::decide_hw_fullframe`). JPEG stripes encode in parallel and an
/// unchanged one is skipped on its own, which only works if each carries its *own* cross-frame
/// history. So one instance lives per region for the whole session and nothing in it is rebuilt or
/// recomputed from scratch each frame:
/// - **Reused buffers**: `nv12` holds an 8-bit 4:2:0 x264 frame's pictures, `y_buf` / `u_buf` /
///   `v_buf` and `yuv16` another frame's YUV planes, and `packet_buf` the encoded output, grown
///   in place rather than reallocated per frame.
/// - **Encoder**: `h264_encoder` is the software H.264 session — libx264 in a `gpl` build,
///   OpenH264 otherwise — reused until its geometry (or, for x264, chroma format) changes.
/// - **Cleanup / recovery**: `no_motion_frame_count` counts consecutive static frames,
///   `paint_over_sent` records that the region was cleaned up since it last changed,
///   `h264_burst_frames_remaining` tracks a post-cleanup or recovery streaming burst (held at the
///   paint-over quantizer where `burst_held`), and `dirty_run`, `change_mass`, `unclean_frames`,
///   and `motion` (the share of recent frames in motion) are what `pipeline::cleanup_due` weighs
///   to pick the cleanup's moment and kind; `clean_quality` keeps a constant-quality session at
///   the paint-over quality from a cleanup until the region changes again; `rc_bytes` (the bytes of
///   the region's last frame under its rate control), `rc_debt` (the bytes a cleanup's rate control
///   has spent past its target and not yet repaid), `idle_frames` (a constant-rate cleanup's run
///   of small frames short of the paint-over quality, of empty ones for x264), `same_frames` (of
///   frames the size of the one before), `finest` and `finest_frames` (the finest quality index
///   its rate control has coded at and the frames since), and `over_frames` (its run of frames over
///   `pipeline::OVERSHOOT_BUDGETS` and no finer than `finest`) tell a cleanup that runs through
///   the rate control when it has converged, stalled, or been pinned at its coarsest quantizer,
///   `fine_frames` counts its run of frames at the paint-over quantizer or finer, `measured`,
///   `measuring`, `level_checks`, and
///   `measure_in` are the last measurement of the picture it is refining, whether the frame before
///   was measured, the measurements in a row that found it level, and the frames to the next
///   (`pipeline::plateau`), `settled` records
///   that such a cleanup ran its course under a rate control it cannot hold a quantizer
///   under, so no other starts before the region moves, and `sweep` (the next band's start
///   and the last band's size, as shares of the picture) carries the band sweep a
///   full-frame refresh falls back to (`pipeline::decide_hw_fullframe`), `sweep_frames` its
///   bands so far, `sweep_coarser` the steps they are coded coarser than the refresh,
///   `sweep_pass` those its first pass of two adds, `sweep_opening` whether it is in that pass and
///   `sweep_twice` whether a band of it was coded coarser, which has the second follow,
///   `sweep_again` whether a cleanup fell due in the sweep, on a change it may have passed, which
///   has one more pass follow it, `sweep_bytes` what its last band came to, `sweep_blocked` the
///   frames in a row whose change nothing located, which it waited out, `sweep_beside` whether its
///   frames hold a change beside their bands, `change_named` whether the source named one in the
///   last frame, `change_cost` the bytes a
///   change of the whole picture would come to at the paint-over quality and `change_held` what the
///   last frame's band and the change beside it were to come to (`pipeline::change_steps`),
///   `sweep_held` whether the last frame was one of them, and `sweep_cost` the bytes the whole
///   picture would come to at the refresh's quantizer, by its bands so far (`sweep_first`, by its
///   first); `cleanup_debt` is the
///   bytes a cleanup's frames, the rate control's and the bands, came to past the cleanup's
///   budget a frame, which it waits out (`cleanup_paced`: the last frame was one of them).
/// - **Content-hash damage** (only for sources without external damage, i.e. X11): `last_hash` is
///   the previous frame's content hash, `consecutive_changes` counts changed frames toward the
///   damage-block threshold, and `in_damage_block` / `damage_block_frames_remaining` drive the
///   sustained-motion damage block managed by `content_dirty`.
#[derive(Default)]
pub struct StripeState {
    pub no_motion_frame_count: u32,
    pub paint_over_sent: bool,
    pub dirty_run: u32,
    pub change_mass: f32,
    /// Whether the region moved (`Damage::is_motion`) since its last cleanup.
    pub moved: bool,
    /// Whether a scheduled key frame fell due that waits for the region's next motion
    /// (`StripeState::scheduled_key`).
    pub key_owed: bool,
    pub unclean_frames: u32,
    /// Whether the last cleanup was a key frame (`pipeline::lost_frame` repeats its kind).
    pub cleanup_keyed: bool,
    pub motion: f32,
    /// Whether a shallower reference depth waits for the picture to move.
    pub depth_waits: bool,
    pub burst_held: bool,
    pub clean_quality: bool,
    pub rc_bytes: usize,
    /// Whether a frame since the last cleanup that converged was coded coarser than the paint-over
    /// quality: a frame after it at a finer quantizer codes only what the rate control has room for
    /// and skips the rest, so its quantizer is not the picture's.
    pub left_coarse: bool,
    pub rc_debt: f64,
    pub idle_frames: u32,
    pub over_frames: u32,
    pub same_frames: u32,
    pub finest: Option<u32>,
    pub finest_frames: u32,
    pub settled: bool,
    pub fine_frames: u32,
    pub measured: Option<f32>,
    pub measuring: bool,
    pub level_checks: u32,
    pub measure_in: u32,
    pub sweep: Option<(f64, f64)>,
    pub sweep_frames: u32,
    pub sweep_coarser: u32,
    pub sweep_pass: u32,
    pub sweep_opening: bool,
    pub sweep_twice: bool,
    pub sweep_again: bool,
    pub sweep_bytes: Option<usize>,
    pub sweep_blocked: u32,
    pub sweep_beside: bool,
    pub change_named: bool,
    pub change_cost: f64,
    pub change_held: Option<(f64, f64)>,
    pub sweep_cost: f64,
    pub sweep_first: f64,
    pub sweep_held: bool,
    pub cleanup_debt: f64,
    pub cleanup_paced: bool,
    /// The lowest rate the last cleanup through the rate control came to since it had its whole
    /// time, the key frame that may end it included, 0 where none ran since the region moved, and
    /// whether it runs again for a rate that rose well past that (`StripeState::rate_rose`).
    pub cleanup_kbps: i32,
    pub rate_rerun: bool,
    /// What such cleanups had to spend on the picture as it stands, in kbit, and the frames a whole
    /// one takes at `cleanup_fps`.
    pub cleanup_kbit: f64,
    pub cleanup_frames: i32,
    /// The capture rate the frames that cleanup has left are counted at, 1 at least, or 0 where
    /// what is left is the burst behind a key frame, a number of frames at any rate
    /// (`StripeState::capture_rate_rose`).
    pub cleanup_fps: f64,
    #[cfg(feature = "gpl")]
    pub h264_encoder: Option<H264EncoderWrapper>,
    #[cfg(not(feature = "gpl"))]
    pub h264_encoder: Option<crate::encoders::oh264::Openh264Encoder>,
    pub h264_burst_frames_remaining: i32,
    #[cfg(feature = "gpl")]
    pub y_buf: Vec<u8>,
    #[cfg(feature = "gpl")]
    pub u_buf: Vec<u8>,
    #[cfg(feature = "gpl")]
    pub v_buf: Vec<u8>,
    /// The planes of a 10-bit frame, as 16-bit samples.
    #[cfg(feature = "gpl")]
    pub yuv16: [Vec<u16>; 3],
    /// The two pictures an 8-bit 4:2:0 x264 session converts its frames into in turn, x264
    /// reading the one before through the next encode (`H264EncoderWrapper::held_input`).
    #[cfg(feature = "gpl")]
    pub nv12: Vec<Nv12Planes>,
    pub packet_buf: Vec<u8>,
    pub last_hash: u64,
    pub consecutive_changes: u32,
    pub in_damage_block: bool,
    pub damage_block_frames_remaining: i32,
    /// Whether the last `content_dirty` hashed the region and found it changed: a damage block's
    /// other frames read dirty without a hash.
    pub hash_changed: bool,
    /// The region's blocks, which held still and which are clean (`ledger`), for refining the
    /// ones that held still while others move.
    pub ledger: BlockLedger,
    /// How many of them a frame refines (`ledger::RefinePace`), and how many coarse ones a
    /// capped constant quality refreshes once its peak lets go (`ledger::RefreshPace`).
    pub refine: RefinePace,
    pub refresh: RefreshPace,
}

/// The bits per sample the software H.264 session codes `settings` at: 10 where they ask for it
/// and the build's libx264 opens such a session, else 8.
pub fn h264_bit_depth(settings: &CaptureSettings) -> u32 {
    #[cfg(feature = "gpl")]
    if settings.codec == Codec::H264
        && settings.video_bit_depth >= 10
        && H264EncoderWrapper::ten_bit()
    {
        return 10;
    }
    let _ = settings;
    8
}

/// Fast, non-cryptographic 64-bit content hash used only for in-memory change detection.
///
/// Uses xxh3: a SIMD-friendly hash that processes 64-byte blocks with parallel lanes,
/// delivering near memory-bandwidth throughput. The value is never persisted or sent on the
/// wire, so only the property that identical bytes hash identically matters. A collision
/// between two distinct stripes is ~2^-64, and the next real content change or a requested
/// keyframe repaints any missed update anyway.
fn fast_hash(bytes: &[u8]) -> u64 {
    xxhash_rust::xxh3::xxh3_64_with_seed(bytes, 0)
}

impl StripeState {
    /// Stand in for the compositor damage that X11 capture does not provide: hash this stripe
    /// to decide whether it changed since last frame, and once it is clearly in motion, stop
    /// re-hashing it every frame by committing to a sustained-motion "damage block".
    ///
    /// The hash is not free, and a region that changes every frame would otherwise be re-hashed
    /// forever while always reporting dirty anyway. So after `threshold` consecutive changes the
    /// stripe enters a damage block that just reports dirty for `duration` frames and re-hashes only
    /// on its last two frames, to decide whether to extend the block or let it lapse — trading a
    /// little extra sending for far fewer hashes on exactly the regions that need them least:
    ///
    /// 1. **Inside a damage block**: the stripe is treated as dirty without re-hashing, and the
    ///    block's remaining-frame counter is decremented. The stripe is hashed on the block's last
    ///    two frames: if they differ the region is still moving and the block is renewed for
    ///    another `duration` frames, otherwise the block exits and the change counter resets, so
    ///    motion that stopped inside a block is read as stopped when that block ends, not a block
    ///    later. This keeps a continuously-moving region streaming for `duration` frames per
    ///    re-check rather than hashing every frame.
    /// 2. **Outside a block**: the stripe is hashed and compared to the previous frame. A change
    ///    increments `consecutive_changes`, and reaching `threshold` consecutive changes opens a new
    ///    damage block; an unchanged frame resets the counter to zero.
    ///
    /// Returns `true` whenever the stripe is considered dirty (always true while inside a block).
    pub fn content_dirty(&mut self, bytes: &[u8], threshold: u32, duration: i32) -> bool {
        self.dirty_by(|| fast_hash(bytes), threshold, duration)
    }

    /// `content_dirty` for a stripe hashed elsewhere (on the GPU, where the frame was uploaded):
    /// the same state, read off `hash`.
    pub fn hash_dirty(&mut self, hash: u64, threshold: u32, duration: i32) -> bool {
        self.dirty_by(|| hash, threshold, duration)
    }

    fn dirty_by(&mut self, fast_hash: impl FnOnce() -> u64, threshold: u32, duration: i32) -> bool {
        self.hash_changed = false;
        if self.in_damage_block {
            self.damage_block_frames_remaining -= 1;
            if self.damage_block_frames_remaining == 1 {
                self.last_hash = fast_hash();
            } else if self.damage_block_frames_remaining <= 0 {
                let h = fast_hash();
                if h != self.last_hash {
                    self.hash_changed = true;
                    self.damage_block_frames_remaining = duration;
                } else {
                    self.in_damage_block = false;
                    self.consecutive_changes = 0;
                }
                self.last_hash = h;
            }
            return true;
        }
        let h = fast_hash();
        let changed = h != self.last_hash;
        self.last_hash = h;
        self.hash_changed = changed;
        if changed {
            self.consecutive_changes += 1;
            if self.consecutive_changes >= threshold {
                self.in_damage_block = true;
                self.damage_block_frames_remaining = duration;
            }
        } else {
            self.consecutive_changes = 0;
        }
        changed
    }
}

/// One encoded stripe: the compressed bytes plus geometry and identity metadata.
///
/// The consumer can place and attribute the stripe even when the payload has no header. In
/// `omit_headers` mode the per-stripe wire header is stripped from the bytes; the struct fields
/// carry that information out-of-band.
///
/// # Fields
///
/// * `data` - Compressed payload (JPEG, or the video codec's bitstream). `Arc`-shared so every
///   delivery-layer consumer can retain the frame without copying the bytes.
/// * `codec` - The codec of the payload.
/// * `stripe_y_start` - Y pixel coordinate of the stripe's top edge within the frame.
/// * `stripe_height` - Height of the stripe in pixels.
/// * `frame_id` - Frame sequence number this stripe belongs to.
/// * `reference` - The frame this stripe predicts from.
pub struct EncodedStripe {
    pub data: Arc<Vec<u8>>,
    pub codec: Codec,
    pub stripe_y_start: i32,
    pub stripe_height: i32,
    pub frame_id: i32,
    pub timing: FrameTiming,
    pub reference: Reference,
}

impl EncodedStripe {
    /// The encoded bytes, shared with the encoder's buffer.
    pub fn as_bytes(&self) -> &[u8] {
        &self.data
    }

    /// The codec tag the wire carries: the codec id.
    pub fn data_type(&self) -> i32 {
        self.codec.data_type()
    }

    /// The frame this one predicts from: its id, -1 for a frame that decodes on its own,
    /// -2 where the encoder does not track its references.
    pub fn reference_frame_id(&self) -> i32 {
        self.reference.frame_id()
    }
}

/// When a frame was captured and when its encode began and ended, as CLOCK_MONOTONIC
/// nanoseconds, so a consumer can attribute a frame's age to the host rather than the
/// network or the decoder. An encoder leaves them zero; the capture that ran it stamps
/// every stripe of the frame.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FrameTiming {
    pub capture_ns: i64,
    pub encode_start_ns: i64,
    pub encode_end_ns: i64,
}

impl FrameTiming {
    /// Stamps the stripes of one frame, captured at `capture_ns` and encoded from
    /// `encode_start_ns` until now.
    pub fn stamp(stripes: &mut [EncodedStripe], capture_ns: i64, encode_start_ns: i64) {
        let timing = FrameTiming {
            capture_ns,
            encode_start_ns,
            encode_end_ns: crate::wayland::host::now_ns(),
        };
        for stripe in stripes {
            stripe.timing = timing;
        }
    }
}

/// No JPEG stripe is shorter than this many rows.
const MIN_STRIPE_HEIGHT: i32 = 64;
/// The frames the JPEG stripes' cleanups of one still screen are spread over (`encode_cpu`).
const CLEANUP_STAGGER_FRAMES: usize = 4;

/// Whether the software H.264 session holds its cleanup at the quantizer asked for: libx264
/// does under either rate control, and OpenH264 moves its quantizer only at a constant quality
/// (`Openh264Encoder::update_qp`), so a session that holds none is cleaned up through its rate
/// control (`encode_cpu`), never by a key frame, which that would starve.
pub fn stripes_hold_quantizer(settings: &CaptureSettings) -> bool {
    cfg!(feature = "gpl") || !settings.video_cbr_mode
}

/// Whether a constant-rate x264 session has frames of a cleanup or a burst left to send
/// (`StripeState::h264_burst_frames_remaining`), which code the blocks that held still as skips
/// only on a frame hashed before it is encoded. OpenH264 takes no constant blocks, so its frames
/// keep their hash beside the encode.
pub fn stripes_in_burst(stripes: &[StripeState], settings: &CaptureSettings) -> bool {
    cfg!(feature = "gpl")
        && settings.video_cbr_mode
        && stripes.iter().any(|st| st.h264_burst_frames_remaining > 0)
}

/// Whether a frame that holds still codes the software H.264 session at the paint-over quality
/// instead of its own (`encode_cpu`): at a constant quality, where its cleanup falls due, its
/// burst is held, or it keeps the quality it was cleaned up at. A constant rate holds none there.
pub fn stripes_held_still(stripes: &[StripeState], settings: &CaptureSettings) -> bool {
    !settings.video_cbr_mode
        && settings.use_paint_over_quality
        && settings.video_paintover_crf < settings.video_crf
        && stripes.iter().any(|st| {
            st.clean_quality
                || (st.burst_held && st.h264_burst_frames_remaining > 0)
                || crate::pipeline::cleanup_pending(
                    st,
                    settings.paint_over_trigger(),
                    settings.paint_over_trigger(),
                    true,
                    true,
                )
        })
}

/// One frame of a region's `ledger`, the region at rows `y` to `y + height`: the rectangles of
/// `changed` that reach it, in its own coordinates, read with whether it changed (`dirty`) and
/// whether its hash saw it change (`observed`, `BlockLedger::frame_reported`).
fn ledger_frame(
    ledger: &mut BlockLedger,
    changed: &[Rectangle<i32, Physical>],
    (y, height): (i32, i32),
    dirty: bool,
    observed: bool,
) {
    let local: Vec<Rectangle<i32, Physical>> = changed
        .iter()
        .filter(|r| r.loc.y < y + height && r.loc.y + r.size.h > y)
        .map(|r| Rectangle::new((r.loc.x, r.loc.y - y).into(), r.size))
        .collect();
    ledger.frame_reported(&local, dirty, observed);
}

/// The CPU path's per-frame entry point: decide per region whether it needs sending, and encode
/// those as JPEG stripes across the rayon pool or as one H.264 frame through the build's software
/// encoder (libx264 or OpenH264).
///
/// JPEG is cut into parallel stripes so its CPU cost spreads over the cores and an unchanged
/// stripe is skipped on its own; H.264 is one region covering the frame, its encoder kept across
/// frames for inter-prediction. Persistent `StripeState` keeps encoders, buffers, and the
/// motion/paint-over history the decision needs alive across frames. The per-region decision
/// mirrors `decide_hw_fullframe`'s policy for the full-frame sessions; it is kept as separate code
/// because this path also derives its own damage and cleans H.264 up through its software rate
/// control.
///
/// # Arguments
///
/// * `stripes` - Persistent per-region state vector (resized as needed, encoder state preserved).
/// * `raw_pixels` - Packed BGRA/RGBA pixel buffer (`width * height * 4` bytes).
/// * `width` - Frame width in pixels.
/// * `height` - Frame height in pixels.
/// * `damage_rects` - Where the source says the frame changed: what marks a region dirty without
///   `hash_damage` (Wayland), and with it where the change lies within each region the hash
///   finds dirty, for its block ledger (empty where the source cannot say).
/// * `settings` - Capture settings (quality, mode, rate control, etc.).
/// * `frame_counter` - Current frame number (wrapping `u16`).
/// * `use_gpu` - `true` when the source is RGBA (GLES readback); `false` for BGRA (X11 host).
/// * `hash_damage` - `true` for X11 content-hash change detection; `false` when damage rects
///   are provided.
/// * `requested_idr` - Force a keyframe (client join / reset).
///
/// # Returns
///
/// Vec of [`EncodedStripe`] — empty when nothing changed.
///
/// 1. **Regions**: JPEG takes the core count of stripes, held to `MAX_STRIPES` because the client
///    decodes one picture per stripe, with no stripe thinner than 64 rows (`stripe_count`); H.264
///    takes one region covering the frame. The persistent `stripes` vector is resized to match,
///    preserving per-region state across frames.
/// 2. **Idle fast path**: a frame on which no region can emit anything (no damage / clean
///    hashes, no cleanup due, no burst, no recovery IDR, not streaming) only advances the
///    per-region cleanup bookkeeping inline and returns without dispatching the stripe
///    fan-out, so a static capture never wakes the rayon pool.
/// 3. **Dirty map**: with external compositor damage (`hash_damage == false`) each `damage_rects`
///    rectangle marks every region whose row range it overlaps. With `hash_damage == true` (X11,
///    which has no compositor damage) per-region content hashing drives dirtiness instead, in
///    streaming H.264 too, since the cleanup reads a still region from its content.
/// 4. **Per-region cleanup** (`pipeline::cleanup_due`): a region that changed is cleaned up once
///    it has held still for `paint_over_trigger`, or has kept changing only a little for four
///    times that, at the paint-over JPEG quality or, for H.264, at the paint-over quality: under
///    CBR through libx264's rate control, the frame sent until it codes at the paint-over
///    quantizer or finer in a small frame (`pipeline::convergence`), or its frames have been slice
///    headers alone for `pipeline::EMPTY_S`, with no key frame, and where the encoder reports no
///    quantizer (OpenH264) as a refresh and burst at its rate control's quality; under CRF as the
///    session's rate factor until it changes again, as main's paint-over was, a refresh and
///    then a burst, with no key frame either, as `pipeline::decide_constant_quality` keeps it:
///    the frames held at the rate factor refine the picture past what a key frame at it codes
///    (x264 at CRF 24 and paint-over 16 on a scrolled 1440p page, 51.3 dB after the refresh,
///    48.3 after the 2.7 MB key frame that followed it). The JPEG stripes whose
///    cleanups fall due on one frame are spread over `CLEANUP_STAGGER_FRAMES` frames, so a screen
///    going still costs no one frame the whole screen's cleanup. A region is otherwise sent when
///    it is dirty, while its burst runs, or when streaming mode is on, at the base quality; a
///    newly dirty frame cancels its burst. A constant-rate x264 session is floored at the
///    paint-over quantizer while it moves and the floor lifted for its cleanup
///    (`H264EncoderWrapper::reconfigure_floor`), unless the caller names a floor of its own
///    (`video_min_qp`): the rate control otherwise spends a generous budget coding motion finer
///    than the still picture it leaves (a 1440p scroll at 30 Mbit/s, 22.3 Mbit/s at 57 dB
///    against 13.5 at 46 dB), where the still screen reaches what the rate control gives it
///    either way, and the blocks a moving frame refines code below the floor.
/// 5. **Recovery IDR** (`requested_idr`): forces a send even when static so a reconnecting
///    client can resume. A scheduled one (`pipeline::periodic_idr_due`) waits for the region to
///    change (`StripeState::scheduled_key`): a hashed change has no known extent, so any counts as
///    motion. For H.264 it forces an IDR at the session's own quality and arms the burst (held at
///    the paint-over quantizer at a constant quality, as in `pipeline::decide_hw_fullframe`); for
///    JPEG, where every stripe is already intra, it resends a painted-over stripe at the
///    paint-over quality already on screen so a joining viewer does not see a downgrade.
/// 6. **Encoding**:
///    - **JPEG**: source byte order is RGBA on the GPU readback path and BGRA on
///      X11; each worker thread reuses its thread-local TurboJPEG compressor. Header-less output
///      hands the compressed buffer straight through; otherwise a 6-byte stripe header (`0x03` tag,
///      a reserved byte, frame number, y-start) is prepended so the transport can forward the
///      buffer without re-framing.
///    - **H.264**: the encoder is reused unless the width, height, or (x264) chroma format or
///      depth changed, in which case it is rebuilt and an IDR forced; otherwise CRF and rate are
///      reconfigured live. With libx264, ARGB is converted to YUV here (a conversion failure skips
///      the frame rather than encoding garbage) and the video header is emitted; an 8-bit 4:2:0
///      frame is converted to NV12 laid out as x264's own frames, which x264 encodes where it
///      lies instead of copying it, into the session's two pictures in turn, since x264 reads the
///      one before through the next encode; OpenH264 converts
///      and frames inside `encode_host_argb` with the same header layout, and encodes a 4:4:4
///      request 4:2:0 (said once per process). The live CBR budget is recomputed here from the
///      bitrate/fps (`rate_control`) so it rescales with live changes.
/// 7. **Dispatch**: H.264 runs inline with `h264_fullframe_threads` encode threads, its color
///    conversion split into as many bands (x264: a whole 2560x1600 frame took 0.98 ms on one
///    thread and 0.62 on four; OpenH264 adds four slices and a four-band conversion of its own),
///    or none where the capture hands over the planes ([`encode_cpu_from`]). The slice threads keep the in-frame encode latency inside the frame budget at high
///    resolutions; the cap is four because `zerolatency` makes x264 slice-threaded and more than
///    four slices trips decode glitches in some Chromium builds, and the minus-one leaves
///    headroom for the capture thread. JPEG stripes instead run across the rayon pool, or one
///    after another without `cpu_encode_threading` (`stripes_at_once`).
#[allow(clippy::too_many_arguments)]
pub fn encode_cpu(
    stripes: &mut Vec<StripeState>,
    raw_pixels: &[u8],
    width: i32,
    height: i32,
    damage_rects: &[Rectangle<i32, Physical>],
    settings: &CaptureSettings,
    frame_counter: u16,
    use_gpu: bool,
    hash_damage: bool,
    requested_idr: bool,
) -> Vec<EncodedStripe> {
    encode_cpu_from(
        stripes,
        raw_pixels,
        None,
        width,
        height,
        damage_rects,
        true,
        settings,
        frame_counter,
        use_gpu,
        hash_damage,
        requested_idr,
    )
}

/// A frame's 8-bit 4:2:0 picture as NV12, a luma plane and an interleaved chroma one, laid out
/// as an x264 session encodes it in place (`x264_param_input_layout`): each plane `stride` bytes
/// a row within a buffer padded and aligned as x264's own frames are, which x264 reads without
/// copying it and writes the padding of. Tightly packed where the build has no x264, whose
/// OpenH264 session takes no such picture.
pub struct Nv12Planes {
    buf: Vec<u8>,
    start: [usize; 2],
    pub stride: [usize; 2],
    pub width: usize,
    pub height: usize,
    #[cfg(feature = "gpl")]
    in_place: bool,
}

impl Nv12Planes {
    /// Black planes for a `width` x `height` picture, both even.
    pub fn new(width: usize, height: usize) -> Self {
        let layout = x264_input_layout(width, height);
        #[cfg(feature = "gpl")]
        let in_place = layout.is_some();
        let layout = layout.unwrap_or(InputLayout {
            stride: [width, width],
            offset: [0, 0],
            size: [width * height, width * height / 2],
        });
        const ALIGN: usize = 64;
        let luma = layout.size[0].next_multiple_of(ALIGN);
        let mut buf = vec![128u8; ALIGN + luma + layout.size[1]];
        let base = buf.as_ptr().align_offset(ALIGN);
        buf[base..base + layout.size[0]].fill(16);
        Self {
            buf,
            start: [base + layout.offset[0], base + luma + layout.offset[1]],
            stride: layout.stride,
            width,
            height,
            #[cfg(feature = "gpl")]
            in_place,
        }
    }

    /// The luma and chroma planes from their first pixel, `stride` bytes a row for the picture's
    /// rows.
    pub fn planes(&self) -> (&[u8], &[u8]) {
        let (y, uv) = self.extents();
        (&self.buf[y], &self.buf[uv])
    }

    /// [`Self::planes`], to write.
    pub fn planes_mut(&mut self) -> (&mut [u8], &mut [u8]) {
        let (y, uv) = self.extents();
        let (head, tail) = self.buf.split_at_mut(uv.start);
        (&mut head[y], &mut tail[..uv.len()])
    }

    /// The address of the first luma pixel, which names the picture to the session holding it
    /// (`H264EncoderWrapper::held_input`).
    pub fn id(&self) -> *const u8 {
        self.buf[self.start[0]..].as_ptr()
    }

    fn extents(&self) -> (std::ops::Range<usize>, std::ops::Range<usize>) {
        let y = self.start[0]..self.start[0] + self.stride[0] * self.height;
        let uv = self.start[1]..self.start[1] + self.stride[1] * self.height / 2;
        (y, uv)
    }
}

/// Where each plane of an NV12 picture lies in its buffer: `stride` bytes a row, the first pixel
/// `offset` bytes in, the buffer `size` bytes.
struct InputLayout {
    stride: [usize; 2],
    offset: [usize; 2],
    size: [usize; 2],
}

/// The planes an 8-bit 4:2:0 x264 session of `width` x `height` encodes in place, which the
/// library lays out for the CPU it runs on; `None` where the linked x264 is not patched to.
#[cfg(all(feature = "gpl", x264_in_place))]
fn x264_input_layout(width: usize, height: usize) -> Option<InputLayout> {
    unsafe {
        let mut param: codec_sys::x264::x264_param_t = std::mem::zeroed();
        codec_sys::x264::x264_param_default(&mut param);
        param.i_width = width as i32;
        param.i_height = height as i32;
        param.i_csp = codec_sys::x264::X264_CSP_I420 as i32;
        param.i_bitdepth = 8;
        let (mut stride, mut offset, mut size) = ([0i32; 2], [0i32; 2], [0i64; 2]);
        if codec_sys::x264::x264_param_input_layout(
            &param,
            stride.as_mut_ptr(),
            offset.as_mut_ptr(),
            size.as_mut_ptr(),
        ) < 0
        {
            return None;
        }
        Some(InputLayout {
            stride: stride.map(|v| v as usize),
            offset: offset.map(|v| v as usize),
            size: size.map(|v| v as usize),
        })
    }
}

#[cfg(not(all(feature = "gpl", x264_in_place)))]
fn x264_input_layout(_width: usize, _height: usize) -> Option<InputLayout> {
    None
}

/// [`encode_cpu`] with the frame's picture already converted (`planes`): an 8-bit 4:2:0 x264
/// session encodes it in place and leaves `raw_pixels` unread, which a capture converting straight
/// from the screen's memory never wrote. x264 reads the picture through the next encode
/// ([`held_input`]).
///
/// `current` says whether `damage_rects` holds every change of this frame against the one
/// before, as a compositor's damage or this frame's own hash does. Only then does x264 code the
/// blocks they leave out as skips without analysis (`H264EncoderWrapper::constant_blocks`):
/// rectangles read from the frame before's hash (a Turbo frame's) leave out a block that held
/// still there and changes in this frame, which a skip would show as it was.
#[allow(clippy::too_many_arguments)]
pub fn encode_cpu_from(
    stripes: &mut Vec<StripeState>,
    raw_pixels: &[u8],
    planes: Option<&Nv12Planes>,
    width: i32,
    height: i32,
    damage_rects: &[Rectangle<i32, Physical>],
    current: bool,
    settings: &CaptureSettings,
    frame_counter: u16,
    use_gpu: bool,
    hash_damage: bool,
    requested_idr: bool,
) -> Vec<EncodedStripe> {
    #[cfg(not(feature = "gpl"))]
    let _ = (planes, current);
    let codec = settings.codec;
    let scheduled = codec.is_video() && crate::pipeline::periodic_idr_due(settings, frame_counter);
    let n_processing_stripes = stripe_count(height, codec);

    if stripes.len() != n_processing_stripes {
        stripes.resize_with(n_processing_stripes, StripeState::default);
    }

    let stripe_geometries = compute_stripe_geometries(height as usize, n_processing_stripes, codec);

    // Idle fast path: a static frame must still advance every stripe's paint-over countdown,
    // but nothing else — so when no stripe can emit anything this frame, do that bookkeeping
    // inline and return before the rayon fan-out. Waking the whole worker pool 60x/s for
    // no-op stripes is the dominant idle cost (tens of percent of a core), dwarfing the real
    // per-frame work. "Static" is known up front for damage-authoritative sources (Wayland:
    // empty damage list); hash-damage sources (X11) instead take a sequential early-exit
    // hash scan, probing the most-recently-dirty stripe first so live content bails out
    // after a single stripe hash. A clean scan performs exactly the state transitions
    // `content_dirty` would (hash unchanged, change streak reset), so the damage-block
    // machinery observes no difference.
    let coded_quality = |st: &StripeState| -> Option<u32> {
        cfg_if::cfg_if! {
            if #[cfg(feature = "gpl")] {
                st.h264_encoder.as_ref().and_then(H264EncoderWrapper::last_qp)
            } else {
                let _ = st;
                None
            }
        }
    };
    let holds = stripes_hold_quantizer(settings);
    // A constant-rate stripe is cleaned up through its rate control: x264 refines a still screen
    // within its buffer, and OpenH264, which moves its quantizer only by a rebuild, past its frame
    // skip, a skipped frame telling nothing of the picture (`rc_bytes` 0).
    let converges = codec.is_video() && settings.video_cbr_mode;
    #[cfg(feature = "gpl")]
    let motion_floor = if settings.video_min_qp > 0 || !converges {
        settings.video_min_qp
    } else {
        settings.video_paintover_crf.max(0)
    };
    // x264's rate control reaches the paint-over quantizer within frames of motion ending, on frames
    // that skip most of the picture: a picture coded coarser before them is owed its cleanup.
    let cleanup_owed = |st: &StripeState| converges && settings.cleans_up() && st.left_coarse;
    let paint_over_armed = |st: &StripeState| {
        if !codec.is_video() {
            return settings.use_paint_over_quality
                && settings.paint_over_jpeg_quality > settings.jpeg_quality;
        }
        crate::pipeline::paint_over_improves(
            settings,
            crate::pipeline::EncoderQuality {
                last: coded_quality(st),
                bytes: None,
                holds,
                reopens: false,
                keys: true,
                band: None,
                coarse_pass: 0,
                measures: false,
                psnr: None,
                refit: None,
                follows_cap: false,
                finer: 0,
                ends_on_key: false,
            },
        )
    };
    let trigger_frames = settings.paint_over_trigger();
    // A stripe's change is read from its hash, of no known extent, so a caret reads as motion:
    // its cleanup waits the trigger, through the rate control or not.
    let start_frames = trigger_frames;
    let idle_candidate = damage_rects.is_empty()
        && !requested_idr
        && !(codec.is_video() && settings.video_streaming_mode);
    if idle_candidate {
        // A capped CRF its peak let go with coarse blocks left has a refresh to send
        // (`BlockLedger::refresh`).
        let refresh_due = |st: &StripeState| {
            cfg_if::cfg_if! {
                if #[cfg(feature = "gpl")] {
                    st.ledger.coarse()
                        && st.h264_encoder.as_ref().is_some_and(|e| e.capped() && !e.peak_bound())
                } else {
                    let _ = st;
                    false
                }
            }
        };
        let no_pending_send = |st: &StripeState| {
            (!codec.is_video() || st.h264_burst_frames_remaining <= 0)
                && !crate::pipeline::cleanup_pending(
                    st,
                    trigger_frames,
                    start_frames,
                    paint_over_armed(st) || cleanup_owed(st),
                    false,
                )
                && !refresh_due(st)
        };
        let quiescent = if !hash_damage {
            stripes.iter().all(no_pending_send)
        } else {
            let width_bytes = width as usize * 4;
            let hint = stripes
                .iter()
                .enumerate()
                .min_by_key(|(_, st)| st.no_motion_frame_count)
                .map(|(i, _)| i)
                .unwrap_or(0);
            let clean = |i: usize| {
                let st = &stripes[i];
                if !no_pending_send(st) || st.in_damage_block {
                    return false;
                }
                let (y, h) = stripe_geometries[i];
                let bytes = &raw_pixels[y * width_bytes..(y + h) * width_bytes];
                fast_hash(bytes) == st.last_hash
            };
            clean(hint) && (0..stripes.len()).filter(|&i| i != hint).all(clean)
        };
        if quiescent {
            for st in stripes.iter_mut() {
                let armed = paint_over_armed(st) || cleanup_owed(st);
                crate::pipeline::cleanup_due(
                    st,
                    trigger_frames,
                    start_frames,
                    armed,
                    true,
                    false,
                    Damage::None,
                );
                st.consecutive_changes = 0;
                st.key_owed |= scheduled;
                st.ledger.frame([]);
                #[cfg(feature = "gpl")]
                if let Some(enc) = st.h264_encoder.as_mut() {
                    enc.idle(settings);
                }
            }
            return Vec::new();
        }
    }
    let mut stripe_is_dirty = vec![false; n_processing_stripes];
    if !damage_rects.is_empty() {
        for rect in damage_rects {
            let r_y_start = rect.loc.y.max(0) as usize;
            let r_y_end = (rect.loc.y + rect.size.h).min(height) as usize;
            if r_y_start < r_y_end {
                for (i, &(s_y, s_h)) in stripe_geometries.iter().enumerate() {
                    let s_end = s_y + s_h;
                    if r_y_start < s_end && r_y_end > s_y {
                        stripe_is_dirty[i] = true;
                    }
                }
            }
        }
    }

    let width_usize = width as usize;
    let video = codec.is_video();
    let video_crf = settings.video_crf;
    let video_po_crf = settings.video_paintover_crf;
    let video_burst = settings.video_paintover_burst_frames;
    let video_fullcolor = settings.video_fullcolor;
    #[cfg(feature = "gpl")]
    let bit_depth = h264_bit_depth(settings);
    let video_streaming = settings.video_streaming_mode;
    let jpeg_q = settings.jpeg_quality;
    let paint_q = settings.paint_over_jpeg_quality;
    let target_fps = settings.target_fps;
    let omit_headers = settings.omit_stripe_headers;
    let damage_block_threshold = settings.damage_block_threshold;
    let damage_block_duration = settings.damage_block_duration as i32;
    let video_cbr = settings.video_cbr_mode;
    // OpenH264 sizes its own buffer, so only x264 reads the VBV.
    #[cfg_attr(not(feature = "gpl"), allow(unused_variables))]
    let (video_bitrate, video_vbv) = rate_control(settings);
    #[cfg(feature = "gpl")]
    let cleanup_vbv = cleanup_vbv_kbit(settings, video_bitrate).max(video_vbv);
    // x264 runs the H.264 thread policy, as OpenH264 does internally.
    #[cfg(feature = "gpl")]
    let h264_threads = crate::encoders::session::h264_fullframe_threads(settings);
    // A frame of x264's slices, one a thread, that refines nothing.
    #[cfg(feature = "gpl")]
    let empty_bytes = crate::encoders::codec::VIDEO_HEADER_LEN
        + crate::pipeline::EMPTY_SLICE_BYTES * h264_threads as usize;
    #[cfg(not(feature = "gpl"))]
    let empty_bytes = 0;
    #[cfg(feature = "gpl")]
    let csc_bands = h264_threads.max(1) as usize;
    if video && video_fullcolor && !crate::encoders::software_fullcolor(Codec::H264) {
        static FULLCOLOR_LOGGED: std::sync::atomic::AtomicBool =
            std::sync::atomic::AtomicBool::new(false);
        if !FULLCOLOR_LOGGED.swap(true, std::sync::atomic::Ordering::Relaxed) {
            eprintln!(
                "[software] 4:4:4 full-color requested; OpenH264 is 4:2:0-only, encoding 4:2:0."
            );
        }
    }

    // A still screen reaches every JPEG stripe's cleanup on the same frame; spread them over
    // `CLEANUP_STAGGER_FRAMES` frames so no one frame carries the whole screen's. An H.264 session
    // refining through its rate control takes no other cleanup until that one ends.
    let per_frame = stripes.len().div_ceil(CLEANUP_STAGGER_FRAMES).max(1);
    let refining = stripes
        .iter()
        .filter(|st| converges && st.h264_burst_frames_remaining > 0)
        .count();
    let mut granted = 0;
    let cleanup_allowed: Vec<bool> = stripes
        .iter()
        .map(|st| {
            if !crate::pipeline::cleanup_pending(
                st,
                trigger_frames,
                start_frames,
                paint_over_armed(st) || cleanup_owed(st),
                false,
            ) {
                return true;
            }
            granted += 1;
            granted <= per_frame && refining + granted <= stripes.len()
        })
        .collect();

    let stripe_body = |(i, stripe_state): (usize, &mut StripeState)| -> Option<EncodedStripe> {
        if i >= stripe_geometries.len() {
            return None;
        }
        let (y_start, actual_height) = stripe_geometries[i];
        let start_idx = y_start * width_usize * 4;
        let end_idx = start_idx + (actual_height * width_usize * 4);
        let stripe_bytes = &raw_pixels[start_idx..end_idx];

        let is_dirty = if !hash_damage {
            stripe_is_dirty[i]
        } else {
            stripe_state.content_dirty(stripe_bytes, damage_block_threshold, damage_block_duration)
        };
        stripe_state.ledger.fit(width, actual_height as i32);
        let observed = if hash_damage {
            stripe_state.hash_changed
        } else {
            is_dirty
        };
        ledger_frame(
            &mut stripe_state.ledger,
            damage_rects,
            (y_start as i32, actual_height as i32),
            is_dirty,
            observed,
        );
        let armed = paint_over_armed(stripe_state);
        if converges {
            stripe_state.capture_rate_rose(target_fps);
        }
        let cleanup = crate::pipeline::cleanup_due(
            stripe_state,
            trigger_frames,
            start_frames,
            armed || cleanup_owed(stripe_state),
            cleanup_allowed[i],
            false,
            if is_dirty {
                Damage::Unknown
            } else {
                Damage::None
            },
        );
        // A paint-over that falls due on a capped CRF while its peak binds, which would code it
        // coarse, or once it let go on blocks it coded bound and has yet to refresh or refreshed
        // at its own quality since, or that the room its bucket has left cannot take in one frame
        // (`H264EncoderWrapper::holds_cleanup`), is owed to the still blocks instead
        // (`BlockLedger::spent`), which the refresh codes at the paint-over quality within the
        // peak once it lets go: x264's rate factor reads a still frame over a refreshed page as
        // next to no complexity and codes the paint-over in one frame past it.
        #[cfg(feature = "gpl")]
        let cleanup = if cleanup == Cleanup::Refresh
            && video
            && !video_cbr
            && stripe_state.h264_encoder.as_ref().is_some_and(|e| {
                e.capped()
                    && (e.peak_bound()
                        || stripe_state.ledger.coarse()
                        || stripe_state.ledger.fresh()
                        || !e.holds_cleanup(video_po_crf))
            }) {
            if stripe_state.ledger.spent() {
                stripe_state.refresh = Default::default();
            }
            Cleanup::None
        } else {
            cleanup
        };
        let force_idr_all = requested_idr || stripe_state.scheduled_key(scheduled, is_dirty);
        let mut send_this_stripe = is_dirty || cleanup != Cleanup::None || force_idr_all;
        let mut quality_or_crf = if !video { jpeg_q } else { video_crf };
        let mut force_idr = video && (force_idr_all || cleanup == Cleanup::Key);
        if force_idr {
            stripe_state.key_owed = false;
        }
        // A key frame asked for codes a clean stripe again at its rate control's quality: it is due
        // its cleanup again, as after a loss, a trigger period on (`pipeline::decide_hw_fullframe`).
        if requested_idr && video && cleanup == Cleanup::None {
            stripe_state.lost_frame();
        }
        let mut hold = None;
        let quality = crate::pipeline::EncoderQuality {
            last: coded_quality(stripe_state),
            bytes: None,
            holds,
            reopens: false,
            keys: true,
            band: None,
            coarse_pass: 0,
            measures: false,
            psnr: None,
            refit: None,
            follows_cap: false,
            finer: 0,
            ends_on_key: false,
        };
        let refresh_crf = crate::pipeline::held_refresh_quality(settings, quality) as i32;
        if cleanup != Cleanup::None {
            if !video {
                quality_or_crf = paint_q;
            } else if cleanup == Cleanup::Key {
                hold = Some(video_po_crf);
            } else if holds && !converges {
                hold = Some(refresh_crf);
            }
        } else if force_idr_all && !is_dirty && !video && armed && stripe_state.paint_over_sent {
            quality_or_crf = paint_q;
        }
        if converges
            && stripe_state.h264_burst_frames_remaining > 0
            && !is_dirty
            && cleanup == Cleanup::None
        {
            let budget = crate::pipeline::frame_budget(video_bitrate, target_fps);
            let bytes = (stripe_state.rc_bytes > 0).then_some(stripe_state.rc_bytes);
            stripe_state.idle_frames = if bytes.is_some_and(|b| b <= empty_bytes) {
                stripe_state.idle_frames.saturating_add(1)
            } else {
                0
            };
            // A run of a trigger period: after a key frame coded coarser, x264 codes the frames that
            // follow at a fine quantizer while skipping most of the picture, so one small one says
            // nothing of the picture.
            stripe_state.fine_frames = if crate::pipeline::convergence(
                quality.last,
                bytes,
                settings.video_paintover_crf.max(0) as u32,
                budget,
            ) == crate::pipeline::Convergence::Converged
            {
                stripe_state.fine_frames.saturating_add(1)
            } else {
                0
            };
            if stripe_state.fine_frames >= trigger_frames {
                stripe_state.ledger.cleaned();
                stripe_state.left_coarse = false;
            }
            if stripe_state.fine_frames >= trigger_frames
                || f64::from(stripe_state.idle_frames) >= crate::pipeline::EMPTY_S * target_fps
            {
                stripe_state.h264_burst_frames_remaining = 0;
            }
        }
        // A cleanup through the rate control that ended at a lower rate runs again
        // (`StripeState::rate_rose`).
        let rerun = std::mem::take(&mut stripe_state.rate_rerun) && video && converges && !is_dirty;
        send_this_stripe |= rerun;
        // Whether this frame is the cleanup's or its burst's, which a refresh leaves alone.
        let mut cleaning = cleanup != Cleanup::None || rerun;
        if is_dirty {
            stripe_state.h264_burst_frames_remaining = 0;
        } else if video
            && converges
            && (cleanup != Cleanup::None || rerun || (force_idr && video_burst > 0 && armed))
        {
            // Neither encoder has a refresh after its rate control: it refines for as long as it
            // gains, x264 at 0.5 Mbit/s at 8 fps 1.7 dB a second still at 10 s, and OpenH264 at
            // 1080p first waits out seconds of frame skip after the frame that changed the page.
            let frames = crate::pipeline::refine_frames(settings);
            stripe_state.begin_cleanup(frames, video_bitrate, target_fps, rerun);
            stripe_state.burst_held = false;
            stripe_state.idle_frames = 0;
            stripe_state.fine_frames = 0;
        } else if video && (force_idr || cleanup != Cleanup::None) && video_burst > 0 {
            stripe_state.h264_burst_frames_remaining = video_burst;
            stripe_state.cleanup_fps = 0.0;
            stripe_state.burst_held =
                holds && (cleanup != Cleanup::None || (armed && !settings.video_cbr_mode));
        } else if video && stripe_state.h264_burst_frames_remaining > 0 {
            stripe_state.h264_burst_frames_remaining -= 1;
            stripe_state.cleanup_frame(video_bitrate, target_fps);
            send_this_stripe = true;
            cleaning = true;
            if stripe_state.burst_held && armed {
                hold = Some(refresh_crf);
            }
        }
        // Only x264's refresh and the peak's spent cleanup read it.
        #[cfg(not(feature = "gpl"))]
        let _ = cleaning;
        // A constant-quality stripe is cleaned up through its session quality, as main's
        // paint-over was (`pipeline::decide_constant_quality`): x264's rate factor or
        // OpenH264's rebuild at the held index, where a key frame takes the library's intra
        // offset. It stays there until the stripe changes again; a requested key frame is
        // coded at the session's own quality.
        if video && !video_cbr {
            if is_dirty || !armed {
                stripe_state.clean_quality = false;
            }
            if cleanup != Cleanup::None {
                stripe_state.clean_quality = true;
            }
            if stripe_state.clean_quality && hold.is_none() && !force_idr_all {
                hold = Some(video_po_crf);
            }
        }
        if video && video_streaming {
            send_this_stripe = true;
        }
        // A capped CRF its peak let go codes again the blocks it coded while bound that held
        // still since, so many a frame (`BlockLedger::refresh`), the rest held as skips, the
        // ones owed their paint-over first and at it on a still stripe's frame
        // (`BlockLedger::refresh_owed`); a still stripe's frames are sent for it. A cleanup already
        // running, and its burst, run as they would without.
        #[cfg(feature = "gpl")]
        let refresh = if video && !video_cbr && !force_idr && !cleaning {
            let unbound = stripe_state
                .h264_encoder
                .as_ref()
                .is_some_and(|e| e.capped() && !e.peak_bound());
            let blocks = stripe_state.ledger.blocks();
            let most = if unbound && stripe_state.ledger.coarse() {
                stripe_state.refresh.most(blocks)
            } else {
                0
            };
            if most == 0 {
                None
            } else if !is_dirty && let Some((now, wait)) = stripe_state.ledger.refresh_owed(most) {
                let key = now.none_like();
                Some((now, key, wait, true))
            } else {
                stripe_state
                    .ledger
                    .refresh_keyed(most)
                    .map(|(now, key, wait)| (now, key, wait, false))
            }
        } else {
            None
        };
        #[cfg(feature = "gpl")]
        if refresh.is_some() {
            send_this_stripe = true;
        }
        #[cfg(feature = "gpl")]
        if video
            && !send_this_stripe
            && let Some(enc) = stripe_state.h264_encoder.as_mut()
        {
            enc.idle(settings);
        }

        if send_this_stripe {
            if !video {
                let pixel_format = if use_gpu {
                    turbojpeg::PixelFormat::RGBA
                } else {
                    turbojpeg::PixelFormat::BGRA
                };
                let img = turbojpeg::Image {
                    pixels: stripe_bytes,
                    width: width_usize,
                    pitch: width_usize * 4,
                    height: actual_height,
                    format: pixel_format,
                };
                JPEG_COMPRESSOR.with(|cell| -> Option<EncodedStripe> {
                    let mut slot = cell.borrow_mut();
                    if slot.is_none() {
                        *slot = Some(turbojpeg::Compressor::new().ok()?);
                    }
                    let compressor = slot.as_mut().unwrap();
                    compressor.set_quality(quality_or_crf).ok()?;
                    let jpeg = compressor.compress_to_vec(img).ok()?;
                    let data = if omit_headers {
                        jpeg
                    } else {
                        stripe_state.packet_buf.clear();
                        push_jpeg_header(
                            &mut stripe_state.packet_buf,
                            frame_counter,
                            y_start as u16,
                        );
                        stripe_state.packet_buf.extend_from_slice(&jpeg);
                        std::mem::take(&mut stripe_state.packet_buf)
                    };
                    Some(EncodedStripe {
                        data: Arc::new(data),
                        codec: Codec::Jpeg,
                        stripe_y_start: y_start as i32,
                        stripe_height: actual_height as i32,
                        frame_id: i32::from(frame_counter),
                        timing: FrameTiming::default(),
                        reference: Reference::Untracked,
                    })
                })
            } else {
                cfg_if::cfg_if! {
                    if #[cfg(feature = "gpl")] {
                let needs_reinit = if let Some(ref enc) = stripe_state.h264_encoder {
                    // The reopen's key frame blurs a picture that holds still until its cleanup
                    // is through again, so a depth given back for its cost to code and decode
                    // waits for a key frame or a region in motion. One taken back meanwhile asks
                    // for the key frame of a reopen all the same: it answers a run of frames left
                    // out.
                    let depth = settings.video_reference_frames;
                    let shallower = depth > 0 && (enc.reference_frames == 0 || depth < enc.reference_frames);
                    let waits = shallower
                        && !force_idr
                        && !(is_dirty && stripe_state.motion > crate::pipeline::LOW_MOTION_SHARE);
                    let taken_back = std::mem::replace(&mut stripe_state.depth_waits, waits) && !waits;
                    enc.width != width_usize as i32
                        || enc.height != actual_height as i32
                        || enc.is_i444 != video_fullcolor
                        || enc.bit_depth != bit_depth
                        || (enc.reference_frames != depth && !waits)
                        || taken_back
                } else {
                    true
                };

                // A constant rate holds the frame at its quantizer (`hold_quantizer`); a
                // constant quality codes it at that rate factor.
                let x264_crf = if video_cbr { quality_or_crf } else { hold.unwrap_or(quality_or_crf) };
                if needs_reinit {
                    stripe_state.h264_encoder = H264EncoderWrapper::with_depth(
                        width_usize as i32,
                        actual_height as i32,
                        x264_crf,
                        video_fullcolor,
                        bit_depth,
                        target_fps,
                        h264_threads,
                        video_cbr,
                        video_bitrate,
                        video_vbv,
                        settings.video_min_qp,
                        settings.video_max_qp,
                        settings.video_reference_frames,
                    );
                    force_idr = true;
                } else if let Some(ref mut enc) = stripe_state.h264_encoder {
                    enc.reconfigure_crf(x264_crf);
                    let cleaning = converges && stripe_state.h264_burst_frames_remaining > 0;
                    let vbv = if cleaning { cleanup_vbv } else { video_vbv };
                    enc.reconfigure_rate(video_bitrate, vbv, target_fps);
                    enc.reconfigure_floor(if cleaning { settings.video_min_qp } else { motion_floor });
                }

                // A stripe moving at the session's quality refines the blocks of it that held
                // still and are not clean, at the paint-over quality: a quantizer offset from
                // the rate control's last, or from the session's rate factor. A capped CRF
                // refines nothing while its peak binds: the offsets would code the blocks from a
                // rate factor the peak has raised, coarser than the quality they count clean at.
                let peak_bound = stripe_state
                    .h264_encoder
                    .as_ref()
                    .is_some_and(H264EncoderWrapper::peak_bound);
                let refines = video
                    && armed
                    && is_dirty
                    && cleanup == Cleanup::None
                    && hold.is_none()
                    && !force_idr
                    && !peak_bound
                    && refresh.is_none();
                let plan = refines
                    .then(|| {
                        let blocks = stripe_state.ledger.blocks();
                        let most = stripe_state.refine.most(blocks, video_cbr);
                        stripe_state.ledger.plan(trigger_frames, most, usize::MAX)
                    })
                    .flatten();
                if let Some(ref mut enc) = stripe_state.h264_encoder {
                    if let Some(q) = hold.filter(|_| video_cbr) {
                        enc.hold_quantizer(q);
                    }
                    let refinement = plan.map(|plan| {
                        let refinement = crate::ledger::Refinement {
                            plan,
                            target: video_po_crf - crate::ledger::REFINE_FINER as i32,
                            reach: u32::MAX,
                            from: if video_cbr {
                                enc.last_qp().map_or(video_crf, |q| q as i32)
                            } else {
                                video_crf
                            },
                        };
                        enc.refine_blocks(&refinement.plan, refinement.offset() as f32);
                        refinement
                    });
                    // A still refresh frame is held at the stripe's quality as a quantizer, the
                    // session's own or the paint-over one it was cleaned up to: x264's rate factor
                    // reads a still frame's complexity as next to none and holds the frames after a
                    // peak let go at quantizers anywhere from 51 to 6. One that also moves is the
                    // rate factor's, so the peak's bucket steers it and binds again.
                    // A block owed its paint-over is coded `OWED_FINER` steps past it.
                    if let Some((now, key, wait, paint)) = &refresh {
                        let (quality, finer) = if *paint {
                            (
                                video_po_crf,
                                OWED_FINER as i32,
                            )
                        } else {
                            (x264_crf, X264_REFRESH_FINER as i32)
                        };
                        let finer = if is_dirty {
                            (x264_crf - quality).max(0) + finer
                        } else {
                            finer
                        };
                        enc.refresh_blocks(
                            (!is_dirty).then_some(quality),
                            now,
                            finer as f32,
                            key,
                            (crate::ledger::REFRESH_FINER + crate::ledger::REFRESH_KEY_FINER)
                                as f32,
                            wait,
                        );
                    }
                    // A clean stripe the hash decided passes its still blocks at a constant
                    // rate alone, whose cleanup ends only once its frames come out small; at a
                    // constant quality x264 keeps refining them as without the hash.
                    if (hash_damage && (is_dirty || !video_cbr)) || !current {
                        enc.constant_blocks(std::iter::empty());
                    } else {
                        enc.constant_blocks(stripe_state.ledger.unchanged());
                    }
                    let y_size = width_usize * actual_height;
                    let uv_size = if video_fullcolor { y_size } else { y_size / 4 };
                    let y_stride = width_usize as i32;
                    let uv_stride =
                        (if video_fullcolor { width_usize } else { width_usize / 2 }) as i32;
                    let wide = bit_depth > 8;
                    let nv12 = !wide && !video_fullcolor;
                    let planes = planes.filter(|p| {
                        nv12 && y_start == 0 && p.width == width_usize && p.height == actual_height
                    });
                    // x264 reads the picture it encoded last through this encode, so the frame
                    // is converted into the session's other one.
                    let own = if nv12 && planes.is_none() {
                        let held = enc.held_input();
                        let buffers = &mut stripe_state.nv12;
                        buffers.retain(|p| p.width == width_usize && p.height == actual_height);
                        while buffers.len() < 2 {
                            buffers.push(Nv12Planes::new(width_usize, actual_height));
                        }
                        Some(usize::from(held == Some(buffers[0].id())))
                    } else {
                        None
                    };
                    let conversion_result = if planes.is_some() {
                        Ok(())
                    } else if let Some(i) = own {
                        let target = &mut stripe_state.nv12[i];
                        let strides = (target.stride[0], target.stride[1]);
                        let (y, uv) = target.planes_mut();
                        convert_to_nv12_mt(
                            stripe_bytes,
                            (width_usize * 4) as u32,
                            width_usize,
                            actual_height,
                            use_gpu,
                            y,
                            uv,
                            strides,
                            csc_bands,
                        )
                    } else if wide {
                        let [y16, u16, v16] = &mut stripe_state.yuv16;
                        y16.resize(y_size, 0);
                        u16.resize(uv_size, 0);
                        v16.resize(uv_size, 0);
                        convert_to_yuv10_mt(
                            stripe_bytes,
                            width_usize * 4,
                            width_usize,
                            actual_height,
                            use_gpu,
                            video_fullcolor,
                            video_fullcolor,
                            y16,
                            u16,
                            v16,
                            (y_stride as usize, uv_stride as usize),
                            csc_bands,
                        );
                        Ok(())
                    } else {
                        if stripe_state.y_buf.len() != y_size {
                            stripe_state.y_buf.resize(y_size, 0);
                        }
                        if stripe_state.u_buf.len() != uv_size {
                            stripe_state.u_buf.resize(uv_size, 0);
                        }
                        if stripe_state.v_buf.len() != uv_size {
                            stripe_state.v_buf.resize(uv_size, 0);
                        }
                        convert_to_yuv_mt(
                            stripe_bytes,
                            (width_usize * 4) as u32,
                            width_usize,
                            actual_height,
                            use_gpu,
                            video_fullcolor,
                            video_fullcolor,
                            false,
                            &mut stripe_state.y_buf,
                            &mut stripe_state.u_buf,
                            &mut stripe_state.v_buf,
                            (y_stride as usize, uv_stride as usize),
                            csc_bands,
                        )
                    };

                    if let Err(e) = conversion_result {
                        eprintln!(
                            "[software] YUV conversion failed for {}x{} stripe: {:?}; skipping",
                            width_usize, actual_height, e
                        );
                        return None;
                    }

                    let coded = if let Some(p) = planes.or(own.map(|i| &stripe_state.nv12[i])) {
                        enc.encode_nv12_with_headers(
                            p,
                            frame_counter,
                            force_idr,
                            omit_headers,
                            &mut stripe_state.packet_buf,
                        )
                    } else {
                        let (y, u, v, scale) = if wide {
                            let [y16, u16, v16] = &stripe_state.yuv16;
                            (sample_bytes(y16), sample_bytes(u16), sample_bytes(v16), 2)
                        } else {
                            (
                                stripe_state.y_buf.as_slice(),
                                stripe_state.u_buf.as_slice(),
                                stripe_state.v_buf.as_slice(),
                                1,
                            )
                        };
                        enc.encode_with_headers(
                            y,
                            u,
                            v,
                            y_stride * scale,
                            uv_stride * scale,
                            uv_stride * scale,
                            frame_counter,
                            force_idr,
                            omit_headers,
                            &mut stripe_state.packet_buf,
                        )
                    };
                    if coded {
                        if hold.is_none() || !video_cbr {
                            stripe_state.rc_bytes = stripe_state.packet_buf.len();
                        }
                        stripe_state.left_coarse |= enc.last_qp().is_some_and(|q| q > video_po_crf.max(0) as u32);
                        let capped = enc.coded_capped();
                        stripe_state.ledger.coded(capped, force_idr);
                        if let Some((now, _, _, _)) = refresh.as_ref().filter(|_| !capped) {
                            stripe_state.ledger.refreshed(now);
                            let blocks = stripe_state.ledger.blocks();
                            stripe_state.refresh.coded(
                                stripe_state.packet_buf.len(),
                                crate::pipeline::frame_budget(video_bitrate, target_fps),
                                blocks,
                            );
                        }
                        if let Some(refinement) = &refinement {
                            let coded = if video_cbr {
                                enc.last_qp().map_or(i32::MAX, |q| q as i32)
                            } else {
                                video_crf
                            };
                            stripe_state.ledger.refinement_coded(refinement, coded);
                        }
                        if video_cbr
                            && hold.is_none()
                            && !force_idr
                            && let Some(coded) = enc.last_qp().map(|q| q as i32)
                        {
                            let budget = crate::pipeline::frame_budget(video_bitrate, target_fps);
                            let blocks = stripe_state.ledger.blocks();
                            stripe_state.refine.coded(
                                refinement.is_some(),
                                coded,
                                stripe_state.packet_buf.len(),
                                budget,
                                blocks,
                            );
                        }
                        if hold.is_some_and(|q| q <= video_po_crf) && !capped && refresh.is_none() {
                            stripe_state.ledger.cleaned();
                        } else if force_idr {
                            stripe_state.ledger.coarsened();
                        }
                        // A cleanup the binding peak held coarse is spent short of its target:
                        // its still blocks are owed the paint-over once the peak lets go.
                        if peak_bound
                            && !video_cbr
                            && cleaning
                            && hold.is_some_and(|q| q < video_crf)
                            && stripe_state.ledger.spent()
                        {
                            stripe_state.refresh = Default::default();
                        }
                        Some(EncodedStripe {
                            data: Arc::new(std::mem::take(&mut stripe_state.packet_buf)),
                            codec: Codec::H264,
                            stripe_y_start: y_start as i32,
                            stripe_height: actual_height as i32,
                            frame_id: i32::from(frame_counter),
                            timing: FrameTiming::default(),
                            reference: enc.last_reference(),
                        })
                    } else {
                        None
                    }
                } else {
                    None
                }
                    } else {
                use crate::encoders::oh264::Openh264Encoder;
                let needs_reinit = stripe_state.h264_encoder.as_ref().is_none_or(|enc| {
                    enc.width() != width_usize || enc.height() != actual_height
                });
                if needs_reinit {
                    stripe_state.h264_encoder = Openh264Encoder::with_size(
                        settings,
                        width_usize,
                        actual_height,
                        quality_or_crf,
                        video_bitrate,
                    );
                    if stripe_state.h264_encoder.is_none() {
                        // Once per process: a geometry OpenH264 refuses (wider than
                        // 3840, say) would otherwise log on every stripe of every frame.
                        static INIT_FAILED_LOGGED: std::sync::atomic::AtomicBool =
                            std::sync::atomic::AtomicBool::new(false);
                        if !INIT_FAILED_LOGGED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                            eprintln!(
                                "[software] OpenH264 init failed for a {}x{} frame; no software H.264 for it",
                                width_usize, actual_height
                            );
                        }
                    }
                    force_idr = true;
                } else if let Some(ref mut enc) = stripe_state.h264_encoder {
                    // OpenH264 moves its quantizer only by a rebuild, which opens on a key
                    // frame, so a held quantizer is that key frame, and the stripe's key-frame
                    // cleanup with it; a still stripe keeps the quantizer it was cleaned at,
                    // since moving it back would rebuild a picture nothing changed in.
                    if let Some(q) = hold {
                        if enc.update_qp(q.max(0) as u32) {
                            stripe_state.change_mass = 0.0;
                        }
                    } else if is_dirty {
                        enc.update_qp(quality_or_crf.max(0) as u32);
                    }
                    enc.reconfigure_rate(video_bitrate, target_fps);
                }

                let coded = stripe_state.h264_encoder.as_mut()?.encode_host_argb(
                    stripe_bytes,
                    width_usize * 4,
                    u64::from(frame_counter),
                    force_idr,
                    use_gpu,
                );
                stripe_state.rc_bytes = coded.as_ref().map_or(0, Vec::len);
                let enc = stripe_state.h264_encoder.as_mut()?;
                match coded {
                    Ok(data) if !data.is_empty() => Some(EncodedStripe {
                        data: Arc::new(data),
                        codec: Codec::H264,
                        stripe_y_start: y_start as i32,
                        stripe_height: actual_height as i32,
                        frame_id: i32::from(frame_counter),
                        timing: FrameTiming::default(),
                        reference: enc.last_reference(),
                    }),
                    Ok(_) => None,
                    Err(e) => {
                        eprintln!("[software] OpenH264 encode failed: {e}");
                        None
                    }
                }
                    }
                }
            }
        } else {
            None
        }
    };
    if !stripes_at_once(settings, n_processing_stripes) {
        stripes
            .iter_mut()
            .enumerate()
            .filter_map(&stripe_body)
            .collect()
    } else {
        stripes
            .par_iter_mut()
            .enumerate()
            .filter_map(&stripe_body)
            .collect()
    }
}

/// Whether a frame's `n` JPEG stripes are coded at once across the rayon pool, or one after
/// another on the encode thread: one region, or a session without `cpu_encode_threading`, takes
/// no other.
fn stripes_at_once(settings: &CaptureSettings, n: usize) -> bool {
    n > 1 && settings.cpu_encode_threading
}

/// Leave frame `frame_id` and every frame after it out of the software H.264 session's
/// predictions: x264 through its reference window, OpenH264 from a long-term reference every
/// consumer holds. False when the encoder cannot, and the caller codes a key frame instead.
pub fn invalidate_reference(stripes: &mut [StripeState], frame_id: u16) -> bool {
    let mut forgotten = true;
    for enc in stripes.iter_mut().filter_map(|s| s.h264_encoder.as_mut()) {
        forgotten &= enc.invalidate_reference(frame_id);
    }
    forgotten
}

/// The picture the software H.264 session still reads after its last encode returned
/// (`H264EncoderWrapper::held_input`), which its owner leaves unchanged: `None` for any other
/// session.
pub fn held_input(stripes: &[StripeState]) -> Option<*const u8> {
    #[cfg(feature = "gpl")]
    return stripes
        .iter()
        .find_map(|s| s.h264_encoder.as_ref()?.held_input());
    #[cfg(not(feature = "gpl"))]
    {
        let _ = stripes;
        None
    }
}

/// Stop the software H.264 session reading the picture it holds ([`held_input`]).
pub fn release_input(stripes: &mut [StripeState]) {
    #[cfg(feature = "gpl")]
    for enc in stripes.iter_mut().filter_map(|s| s.h264_encoder.as_mut()) {
        enc.release_input();
    }
    #[cfg(not(feature = "gpl"))]
    let _ = stripes;
}

/// Every consumer holds frame `frame_id`, or where not `held` was sent it: OpenH264 confirms the
/// long-term reference it marked there. x264 keeps none.
pub fn acknowledge_reference(stripes: &mut [StripeState], frame_id: u16, held: bool) {
    #[cfg(not(feature = "gpl"))]
    for enc in stripes.iter_mut().filter_map(|s| s.h264_encoder.as_mut()) {
        enc.acknowledge_reference(frame_id, held);
    }
    #[cfg(feature = "gpl")]
    let _ = (stripes, frame_id, held);
}

/// Most stripes a JPEG frame is cut into, whatever the encoder host's core count.
///
/// A stripe is a picture of its own on the wire, and the client decodes one per stripe: the
/// count is spent on the viewer's machine, which is not the one it was derived from. Measured
/// decoding a 1080p frame split N ways, WebKit -- the engine a phone or tablet runs -- loses
/// throughput with every stripe added (18.9 fps whole, 9.4 at eight, 3.8 at thirty-two), while
/// Chromium gains up to four and holds through twelve. Eight is where both sit near their best
/// and where the JPEG payload is smallest, so a host with the cores to cut thirty-two no longer
/// hands a tablet a frame it cannot assemble. One stripe is one encode job, so this bounds the
/// encoder's own parallelism with it.
const MAX_STRIPES: usize = 8;

/// How many horizontal regions a frame of `height` is split into, which is the choice of how
/// much encode parallelism to spend on it.
///
/// A video codec streams whole frames, one region; JPEG fans out across cores, held to
/// `MAX_STRIPES` and bounded so no stripe is shorter than `MIN_STRIPE_HEIGHT` rows. Both the
/// encoder and the settings line report from here, so what is logged is what is encoded.
pub fn stripe_count(height: i32, codec: Codec) -> usize {
    if !codec.stripes() || height < MIN_STRIPE_HEIGHT {
        return 1;
    }
    let cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    cores
        .min(MAX_STRIPES)
        .min((height / MIN_STRIPE_HEIGHT) as usize)
        .max(1)
}

/// Frames of the target a constant-rate x264 session is given as its buffer while its cleanup
/// runs through the rate control, or `CLEANUP_FRAME_S` of its rate where that is more: in the
/// session's buffer of a frame and a half x264's row-level control prices a still screen's whole
/// residual against the buffer and coarsens the rows it names a fine quantizer for, so a screen
/// of text at 2 Mbit/s at 1080p sat at 31 dB while the quantizer x264 planned read 19; in four
/// it reached 46 dB in five seconds with no frame over a budget and a half. A row finer than its
/// reference is priced at its whole intra cost against a slice's share of the buffer: at 60 fps
/// four frames held a 1080p page at 0.5 Mbit/s at quantizer 30 and 25-35 dB, or at 51 after a
/// scroll, where 0.2 s reached 55.7 dB in 30 s.
#[cfg(feature = "gpl")]
const CLEANUP_VBV_FRAMES: f64 = 4.0;

/// The buffer, in kbit, of an x264 session at `bitrate_kbps` while it is cleaned up
/// (`CLEANUP_VBV_FRAMES`).
#[cfg(feature = "gpl")]
fn cleanup_vbv_kbit(settings: &CaptureSettings, bitrate_kbps: i32) -> i32 {
    let frames = crate::encoders::vbv_bits(
        (bitrate_kbps as u32).saturating_mul(1000),
        settings.target_fps,
        0.0,
        CLEANUP_VBV_FRAMES,
    ) / 1000;
    let seconds =
        (f64::from(bitrate_kbps.max(0)) * crate::pipeline::CLEANUP_FRAME_S).round() as u32;
    frames.max(seconds).max(1) as i32
}

/// Frames of the target a constant-rate x264 session is given as its buffer where the caller
/// names no `video_vbv_multiplier`. x264's row-level control prices each row against a slice's
/// share of the buffer, so in the frame and a half the other encoders take it coded a moving
/// 1080p window on a 2560x1600 screen at half its target: 1.95 Mbit/s of 4 at 30.4 dB, 2.96 in
/// four frames, 3.52 at 34.6 dB in eight, 3.68 in fifteen, with no latency lost on a LAN (6.2 ms
/// to draw and decode at 1.5 frames, 5.5 at 8). Eight frames hold a frame's worst case to 133 ms
/// of the rate at 60 fps, where fifteen added queue on a slow link for 4% more of the target.
pub const CBR_VBV_FRAMES: f64 = 8.0;

/// The `(bitrate_kbps, vbv_kbit)` the software H.264 encoder is programmed with: the CBR
/// target, with a buffer of `CBR_VBV_FRAMES` unless `video_vbv_multiplier` names one, or the
/// peak of a CRF a positive `video_vbv_multiplier` caps. An uncapped CRF gets a buffer of 0.
fn rate_control(settings: &CaptureSettings) -> (i32, i32) {
    let bitrate = settings.video_bitrate_kbps.max(1);
    if !settings.video_cbr_mode && settings.video_vbv_multiplier <= 0.0 {
        return (bitrate, 0);
    }
    let vbv = (crate::encoders::vbv_bits(
        (bitrate as u32).saturating_mul(1000),
        settings.target_fps,
        settings.keyframe_interval_s,
        if settings.video_cbr_mode && settings.video_vbv_multiplier <= 0.0 {
            CBR_VBV_FRAMES
        } else {
            settings.video_vbv_multiplier
        },
    ) / 1000)
        .max(1) as i32;
    (bitrate, vbv)
}

/// Divide `height` into `n` contiguous regions as `(y_start, height)`, by codec.
///
/// - **JPEG**: JPEG has no vertical subsampling, so stripes may be any height; the heights differ
///   by at most one row — the first `remainder` stripes take one extra each — and every row of
///   the frame is covered.
/// - **Video**: one region, its height forced even since 4:2:0 pairs chroma rows vertically. The
///   deliberate cost is that a single trailing odd row may be left uncovered — preferable to an
///   odd-height picture the encoder cannot represent.
fn compute_stripe_geometries(height: usize, n: usize, codec: Codec) -> Vec<(usize, usize)> {
    if codec.is_video() {
        return vec![(0, height & !1)];
    }
    let mut geoms = Vec::with_capacity(n);
    let mut current_y = 0;
    let base_h = height / n;
    let remainder = height - base_h * n;
    for i in 0..n {
        let s_h = base_h + if i < remainder { 1 } else { 0 };
        geoms.push((current_y, s_h));
        current_y += s_h;
    }
    geoms
}

#[cfg(test)]
mod stripe_count_tests {
    use super::{Codec, MAX_STRIPES, MIN_STRIPE_HEIGHT, stripe_count};

    /// The count is what the client decodes, so a host with many cores cannot raise it: a 4K
    /// frame has room for thirty-three stripes at the minimum height and still gets at most
    /// `MAX_STRIPES`.
    #[test]
    fn a_tall_frame_is_not_cut_into_one_stripe_per_core() {
        let n = stripe_count(2160, Codec::Jpeg);
        assert!(n <= MAX_STRIPES, "a 4K frame cut into {n} stripes");
        assert!(n >= 1, "a 4K frame cut into none");
    }

    /// A stripe still never falls below the minimum height, so a short frame is cut by its own
    /// height rather than by the ceiling.
    #[test]
    fn a_short_frame_is_cut_by_its_height() {
        assert_eq!(stripe_count(MIN_STRIPE_HEIGHT - 1, Codec::Jpeg), 1);
        assert!(stripe_count(MIN_STRIPE_HEIGHT * 2, Codec::Jpeg) <= 2);
    }

    /// A video codec carries one picture a frame whatever the height.
    #[test]
    fn a_video_frame_is_one_region() {
        for codec in Codec::VIDEO {
            assert_eq!(stripe_count(2160, codec), 1, "{codec:?}");
        }
    }
}

#[cfg(test)]
mod tests {
    /// Stripes are coded at once only where there are several and `cpu_encode_threading` is on.
    #[test]
    fn stripes_are_coded_at_once_only_with_cpu_encode_threading() {
        use super::stripes_at_once;
        use crate::CaptureSettings;
        let on = CaptureSettings::default();
        let off = CaptureSettings {
            cpu_encode_threading: false,
            ..Default::default()
        };
        assert!(stripes_at_once(&on, 8));
        assert!(!stripes_at_once(&on, 1));
        assert!(!stripes_at_once(&off, 8));
        assert!(!stripes_at_once(&off, 1));
    }

    /// A CRF session is capped only where a VBV multiplier asks for it, with the buffer that
    /// multiplier names at the configured rate as its peak; CBR always has one.
    #[test]
    fn a_crf_session_takes_a_vbv_only_where_a_multiplier_asks() {
        use crate::CaptureSettings;
        let crf = |mult| CaptureSettings {
            video_bitrate_kbps: 8000,
            video_vbv_multiplier: mult,
            target_fps: 30.0,
            ..Default::default()
        };
        assert_eq!(super::rate_control(&crf(0.0)), (8000, 0));
        assert_eq!(super::rate_control(&crf(12.0)), (8000, 3200));
        let cbr = CaptureSettings {
            video_cbr_mode: true,
            ..crf(0.0)
        };
        assert!(super::rate_control(&cbr).1 > 0);
    }

    use super::{Codec, StripeState, compute_stripe_geometries};

    /// Without `gpl` a constant-rate stripe is cleaned up through OpenH264's rate control past the
    /// frames it skips: a page coded far over the target is followed by seconds of skipped frames,
    /// which say nothing of the picture, and the cleanup refines once they end, where a burst of
    /// a few frames ran out inside them and left the picture as the page's own frame had it.
    #[cfg(not(feature = "gpl"))]
    #[test]
    fn openh264_cleans_up_past_the_frames_it_skips() {
        use crate::CaptureSettings;
        use openh264::decoder::Decoder;
        use openh264::formats::YUVSource;
        let (w, h) = (640, 352);
        let settings = CaptureSettings {
            width: w,
            height: h,
            codec: Codec::H264,
            target_fps: 30.0,
            video_cbr_mode: true,
            video_bitrate_kbps: 150,
            video_streaming_mode: false,
            omit_stripe_headers: true,
            ..Default::default()
        };
        let flat = vec![128u8; (w * h * 4) as usize];
        let page: Vec<u8> = (0..(w * h) as usize)
            .flat_map(|i| {
                let v = if ((i * 2654435761usize) >> 7).is_multiple_of(3) {
                    230
                } else {
                    20
                };
                [v, v, v, 255]
            })
            .collect();
        let mut stripes = Vec::new();
        let mut dec = Decoder::new().expect("decoder");
        let (mut sent, mut skipped_before_last, mut last) = (0usize, false, None);
        for i in 0..900u16 {
            let px = if i < 10 { &flat } else { &page };
            let out = super::encode_cpu(
                &mut stripes,
                px,
                w,
                h,
                &[],
                &settings,
                i,
                false,
                true,
                i == 0,
            );
            for stripe in &out {
                if i >= 10 {
                    sent += 1;
                }
                if let Ok(Some(img)) = dec.decode(&stripe.data) {
                    let stride = img.strides().0;
                    last = Some(
                        (0..h as usize)
                            .flat_map(|r| img.y()[r * stride..r * stride + w as usize].to_vec())
                            .collect::<Vec<u8>>(),
                    );
                }
            }
            if i > 10
                && out.is_empty()
                && stripes
                    .first()
                    .is_some_and(|st| st.h264_burst_frames_remaining > 0)
            {
                skipped_before_last = true;
            }
        }
        let luma: Vec<u8> = page.chunks(4).map(|p| p[0]).collect();
        let picture = last.expect("a picture");
        let mse = picture
            .iter()
            .zip(&luma)
            .map(|(&a, &b)| {
                let d = (f64::from(a) - 16.0) * 255.0 / 219.0 - f64::from(b);
                d * d
            })
            .sum::<f64>()
            / luma.len() as f64;
        let psnr = 10.0 * (255.0f64 * 255.0 / mse.max(1e-9)).log10();
        println!(
            "frames sent after the page: {sent}, skipped inside the cleanup: {skipped_before_last}, {psnr:.1} dB"
        );
        assert!(
            skipped_before_last,
            "the rate control skipped frames inside the cleanup"
        );
        assert!(
            sent > 20,
            "the cleanup refined past the skipped frames: {sent} frames"
        );
        assert!(psnr > 30.0, "{psnr:.1} dB");
    }

    /// The burst behind a key frame keeps its number of frames as a shed capture rate climbs back
    /// past the one the cleanup before it was counted at. OpenH264 has not refined the picture by
    /// then, so its key frame starts another cleanup in place of a burst.
    #[cfg(feature = "gpl")]
    #[test]
    fn a_burst_behind_a_cleanup_at_a_shed_capture_rate_keeps_its_frames() {
        use crate::CaptureSettings;
        let (w, h) = (128, 128);
        let px: Vec<u8> = (0..(w * h * 4) as usize)
            .map(|i| ((i * 2654435761usize) >> 9) as u8)
            .collect();
        let mut stripes = Vec::new();
        let mut frame = 0u16;
        // The frames the stripe has left to send after `frames` more.
        let mut left = |target_fps, keyed, frames: u16| {
            let settings = CaptureSettings {
                width: w,
                height: h,
                codec: Codec::H264,
                target_fps,
                video_cbr_mode: true,
                video_bitrate_kbps: 100,
                video_paintover_burst_frames: 3,
                video_streaming_mode: false,
                ..Default::default()
            };
            for _ in 0..frames {
                frame += 1;
                super::encode_cpu(
                    &mut stripes,
                    &px,
                    w,
                    h,
                    &[],
                    &settings,
                    frame,
                    false,
                    true,
                    keyed,
                );
            }
            stripes[0].h264_burst_frames_remaining
        };
        assert!(left(6.0, false, 10) > 100, "the cleanup runs");
        assert_eq!(left(6.0, false, 190), 0, "and is over");
        assert_eq!(left(6.0, true, 1), 3, "a key frame's burst");
        assert_eq!(left(60.0, false, 1), 2, "one of it coded at the rate back");
    }

    /// A scheduled key frame waits for the software H.264 session to change: a still screen
    /// sends nothing through its intervals, and the first change after one keys the frame, once.
    #[test]
    fn a_scheduled_key_frame_waits_for_the_change() {
        use crate::CaptureSettings;
        let (w, h) = (128, 512);
        let settings = CaptureSettings {
            width: w,
            height: h,
            codec: Codec::H264,
            video_crf: 25,
            use_paint_over_quality: false,
            video_streaming_mode: false,
            keyframe_interval_s: 1.0,
            target_fps: 60.0,
            ..Default::default()
        };
        let mut stripes = Vec::new();
        let px: Vec<u8> = (0..(w * h * 4) as usize).map(|i| (i % 251) as u8).collect();
        let mut encode = |pixels: &[u8], frame: u16| {
            super::encode_cpu(
                &mut stripes,
                pixels,
                w,
                h,
                &[],
                &settings,
                frame,
                false,
                true,
                false,
            )
        };
        assert_eq!(encode(&px, 1).len(), 1, "the first frame is sent");
        assert!(
            (2..200).all(|frame| encode(&px, frame).is_empty()),
            "a still screen sends nothing through its intervals"
        );
        let mut moved = px.clone();
        for b in moved.iter_mut().take((w * 8 * 4) as usize) {
            *b = b.wrapping_add(97);
        }
        let key = encode(&moved, 200);
        assert_eq!(key.len(), 1, "the change sends the frame");
        assert_eq!(key[0].data[1], 0x11, "as the key frame owed");
        for b in moved.iter_mut().take((w * 8 * 4) as usize) {
            *b = b.wrapping_add(31);
        }
        let next = encode(&moved, 201);
        assert_eq!(next.len(), 1);
        assert_ne!(next[0].data[1], 0x11, "once");
    }

    /// Without `gpl` the software H.264 session is one OpenH264 instance for the whole frame,
    /// framed as every video session is: the first frame is an IDR whose wire header carries
    /// y-start 0 and the frame's geometry and decodes on its own to a picture of the frame's
    /// size, a static follow-up sends nothing, and motion confined to the top rows re-sends the
    /// frame as a delta.
    #[cfg(not(feature = "gpl"))]
    #[test]
    fn openh264_codes_the_whole_frame() {
        use crate::CaptureSettings;
        use openh264::decoder::Decoder;
        use openh264::formats::YUVSource;
        let (w, h) = (128, 512);
        let settings = CaptureSettings {
            width: w,
            height: h,
            codec: Codec::H264,
            video_crf: 25,
            use_paint_over_quality: false,
            video_streaming_mode: false,
            ..Default::default()
        };
        let mut stripes = Vec::new();
        let px: Vec<u8> = (0..(w * h * 4) as usize).map(|i| (i % 251) as u8).collect();
        let mut encode = |pixels: &[u8], frame: u16| {
            super::encode_cpu(
                &mut stripes,
                pixels,
                w,
                h,
                &[],
                &settings,
                frame,
                false,
                true,
                false,
            )
        };
        let first = encode(&px, 0);
        assert_eq!(first.len(), 1, "the first frame is sent whole");
        let d = &first[0].data;
        assert_eq!(d[0], 0x04, "video tag");
        assert_eq!(d[1], 0x11, "the first frame is an H.264 key frame");
        assert_eq!(u16::from_be_bytes([d[2], d[3]]), 0, "frame number");
        assert_eq!(u16::from_be_bytes([d[4], d[5]]), 0, "y-start");
        assert_eq!(i32::from(u16::from_be_bytes([d[6], d[7]])), w, "width");
        assert_eq!(i32::from(u16::from_be_bytes([d[8], d[9]])), h, "height");
        assert_eq!((first[0].stripe_y_start, first[0].stripe_height), (0, h));
        let mut dec = Decoder::new().expect("decoder");
        let img = dec
            .decode(&d[crate::encoders::codec::VIDEO_HEADER_LEN..])
            .expect("decode")
            .expect("an IDR decodes on its own");
        assert_eq!(img.dimensions(), (w as usize, h as usize));
        assert!(encode(&px, 1).is_empty(), "a static frame sends nothing");
        let mut moved = px.clone();
        for b in moved.iter_mut().take((w * 8 * 4) as usize) {
            *b = b.wrapping_add(97);
        }
        let top = encode(&moved, 2);
        assert_eq!(top.len(), 1, "motion in the top rows re-sends the frame");
        assert_eq!(
            top[0].data[1], 0x10,
            "an unforced follow-up is an H.264 delta frame"
        );
        assert_eq!(
            u16::from_be_bytes([top[0].data[2], top[0].data[3]]),
            2,
            "frame number"
        );
    }

    /// A stripe hashed elsewhere reads as one hashed here: the same changes, damage blocks and
    /// their renewal for the same sequence of hashes, whatever produced them.
    #[test]
    fn hash_dirty_reads_as_content_dirty() {
        let frames: Vec<Vec<u8>> = [1u8, 1, 2, 1, 1, 1, 1, 1, 3, 4, 5, 6, 7, 7, 7, 7, 7, 7]
            .iter()
            .map(|&v| vec![v; 256])
            .collect();
        let (mut here, mut there) = (StripeState::default(), StripeState::default());
        for frame in &frames {
            assert_eq!(
                here.content_dirty(frame, 2, 3),
                there.hash_dirty(super::fast_hash(frame), 2, 3)
            );
            assert_eq!(here.in_damage_block, there.in_damage_block);
        }
    }

    /// With `threshold = 2` and `duration = 3`, a first change reads dirty and two consecutive
    /// changes open a damage block that holds dirty for three frames without re-hashing; once content
    /// has gone static, the end-of-block re-hash exits the block and the stripe reads clean again.
    #[test]
    fn content_dirty_detects_change_and_damage_block() {
        let mut st = StripeState::default();
        let a = vec![1u8; 256];
        let b = vec![2u8; 256];
        assert!(st.content_dirty(&a, 2, 3));
        assert!(!st.content_dirty(&a, 2, 3));
        assert!(st.content_dirty(&b, 2, 3));
        assert!(st.content_dirty(&a, 2, 3));
        assert!(st.in_damage_block);
        assert!(st.content_dirty(&a, 2, 3));
        assert!(st.content_dirty(&a, 2, 3));
        assert!(st.content_dirty(&a, 2, 3));
        assert!(!st.in_damage_block);
        assert!(!st.content_dirty(&a, 2, 3));

        // Motion through a whole block renews it; motion that stops inside one ends with it.
        let frames: Vec<Vec<u8>> = (0..12u8).map(|i| vec![i; 256]).collect();
        let mut st = StripeState::default();
        for f in &frames {
            assert!(st.content_dirty(f, 2, 3));
        }
        assert!(
            st.in_damage_block,
            "a region moving every frame stays in its block"
        );
        let still = frames.last().unwrap();
        let dirty: Vec<bool> = (0..6).map(|_| st.content_dirty(still, 2, 3)).collect();
        assert_eq!(
            dirty,
            [true, true, false, false, false, false],
            "clean once the block that saw it stop ends"
        );
    }

    /// With compositor damage as the authority (Wayland), a clean frame must still advance the
    /// paint-over countdown and fire the repaint at the trigger, and once every stripe has
    /// latched (`paint_over_sent`) further clean frames must produce nothing — that quiescent
    /// tail is the idle fast path, which skips the stripe fan-out entirely.
    #[test]
    fn clean_frames_countdown_fire_paintover_then_go_quiescent() {
        use crate::CaptureSettings;
        let (w, h) = (64, 128);
        let pixels = vec![128u8; (w * h * 4) as usize];
        let settings = CaptureSettings {
            width: w,
            height: h,
            codec: Codec::Jpeg,
            jpeg_quality: 60,
            paint_over_jpeg_quality: 90,
            use_paint_over_quality: true,
            paint_over_trigger_frames: 5,
            ..Default::default()
        };
        let mut stripes = Vec::new();
        let full = [smithay::utils::Rectangle::new((0, 0).into(), (w, h).into())];
        let dirty = super::encode_cpu(
            &mut stripes,
            &pixels,
            w,
            h,
            &full,
            &settings,
            0,
            false,
            false,
            false,
        );
        assert!(!dirty.is_empty(), "damaged frame must encode");

        let mut painted = Vec::new();
        for frame in 1..=20u16 {
            let out = super::encode_cpu(
                &mut stripes,
                &pixels,
                w,
                h,
                &[],
                &settings,
                frame,
                false,
                false,
                false,
            );
            painted.extend(out.iter().map(|s| (frame, s.stripe_y_start)));
        }
        let per_frame = stripes.len().div_ceil(super::CLEANUP_STAGGER_FRAMES).max(1);
        assert_eq!(
            painted.len(),
            stripes.len(),
            "each stripe is painted over exactly once: {painted:?}"
        );
        assert_eq!(
            painted[0].0, settings.paint_over_trigger_frames as u16,
            "starting at the trigger"
        );
        for (n, (frame, _)) in painted.iter().enumerate() {
            assert_eq!(
                *frame as usize,
                settings.paint_over_trigger_frames as usize + n / per_frame,
                "{per_frame} a frame"
            );
        }
        assert!(
            stripes.iter().all(|st| st.paint_over_sent),
            "all stripes latched after the repaint"
        );
    }

    /// Hash-damage sources (X11) take the sequential-scan fast path: static frames advance
    /// the countdown and fire the paint-over exactly once, the quiescent tail emits nothing,
    /// and a subsequent content change is still detected and encoded (streak state reset by
    /// the fast path must not swallow the wake-up).
    #[test]
    fn hash_scan_idles_after_paintover_and_wakes_on_change() {
        use crate::CaptureSettings;
        let (w, h) = (64, 128);
        let static_px = vec![128u8; (w * h * 4) as usize];
        let changed_px = vec![200u8; (w * h * 4) as usize];
        let settings = CaptureSettings {
            width: w,
            height: h,
            codec: Codec::Jpeg,
            jpeg_quality: 60,
            paint_over_jpeg_quality: 90,
            use_paint_over_quality: true,
            paint_over_trigger_frames: 5,
            damage_block_threshold: 10,
            damage_block_duration: 10,
            ..Default::default()
        };
        let mut stripes = Vec::new();
        let first = super::encode_cpu(
            &mut stripes,
            &static_px,
            w,
            h,
            &[],
            &settings,
            0,
            false,
            true,
            false,
        );
        assert!(
            !first.is_empty(),
            "first frame hashes as changed and encodes"
        );

        let mut painted = Vec::new();
        for frame in 1..=20u16 {
            let out = super::encode_cpu(
                &mut stripes,
                &static_px,
                w,
                h,
                &[],
                &settings,
                frame,
                false,
                true,
                false,
            );
            painted.extend(out.iter().map(|s| (frame, s.stripe_y_start)));
        }
        assert_eq!(
            painted.len(),
            stripes.len(),
            "each stripe is painted over exactly once while static: {painted:?}"
        );
        assert_eq!(painted[0].0, settings.paint_over_trigger_frames as u16);

        let woke = super::encode_cpu(
            &mut stripes,
            &changed_px,
            w,
            h,
            &[],
            &settings,
            21,
            false,
            true,
            false,
        );
        assert!(!woke.is_empty(), "content change after idle must encode");
    }

    /// A caret changing one stripe every fourth frame keeps it from ever holding still for the
    /// trigger, yet that stripe is cleaned up once the low-motion window passes, and the stripes
    /// around it are cleaned up at the trigger as if it were not there.
    #[test]
    fn a_blinking_caret_starves_no_stripe_of_its_cleanup() {
        use crate::CaptureSettings;
        let (w, h) = (64i32, 256i32);
        let settings = CaptureSettings {
            width: w,
            height: h,
            codec: Codec::Jpeg,
            jpeg_quality: 40,
            paint_over_jpeg_quality: 90,
            use_paint_over_quality: true,
            paint_over_trigger_frames: 5,
            damage_block_threshold: 10,
            damage_block_duration: 10,
            ..Default::default()
        };
        let mut stripes = Vec::new();
        let frame = |caret: bool| {
            let mut px = vec![128u8; (w * h * 4) as usize];
            if caret {
                px[(w * 4 * 3) as usize..(w * 4 * 3) as usize + 8].fill(0);
            }
            px
        };
        // The luma DC quantizer of a stripe's JPEG: 3 at the paint-over quality, 20 at the base one.
        let dc_quant = |data: &[u8]| {
            let at = data
                .windows(2)
                .position(|m| m == [0xFF, 0xDB])
                .expect("a quantization table");
            data[at + 5]
        };
        let mut cleaned = std::collections::HashMap::new();
        for n in 0..60u16 {
            let out = super::encode_cpu(
                &mut stripes,
                &frame((n / 4) % 2 == 0),
                w,
                h,
                &[],
                &settings,
                n,
                false,
                true,
                false,
            );
            for s in &out {
                if dc_quant(&s.data) < 8 {
                    cleaned.entry(s.stripe_y_start).or_insert(n);
                }
            }
        }
        let rows = stripes.len();
        assert!(rows > 1, "the frame is striped");
        let caret_stripe = 0;
        let others: Vec<u16> = cleaned
            .iter()
            .filter(|(y, _)| **y != caret_stripe)
            .map(|(_, n)| *n)
            .collect();
        assert_eq!(
            others.len(),
            rows - 1,
            "every still stripe is cleaned up: {cleaned:?}"
        );
        assert!(
            others
                .iter()
                .all(|&n| n <= 5 + super::CLEANUP_STAGGER_FRAMES as u16),
            "at the trigger: {cleaned:?}"
        );
        let at = *cleaned
            .get(&caret_stripe)
            .expect("the caret's stripe is cleaned up too");
        assert!(
            (19..=23).contains(&at),
            "once the low-motion window passes: {at}"
        );
    }

    /// Total rows covered by a geometry — the sum of all stripe heights.
    fn covered(geoms: &[(usize, usize)]) -> usize {
        geoms.iter().map(|&(_, h)| h).sum()
    }

    /// Assert the stripes tile the frame with no gaps or overlap: each stripe's `y_start`
    /// equals the running sum of the preceding heights.
    fn assert_contiguous(geoms: &[(usize, usize)]) {
        let mut y = 0;
        for &(sy, sh) in geoms {
            assert_eq!(sy, y, "stripes must be contiguous");
            y += sh;
        }
    }

    /// JPEG geometry covers the full frame height with contiguous stripes, across a range of
    /// heights (odd ones included) and stripe counts.
    #[test]
    fn jpeg_covers_every_row_including_odd() {
        for &h in &[1usize, 63, 720, 721, 1079, 1080, 1081] {
            for &n in &[1usize, 2, 3, 8, 16] {
                let g = compute_stripe_geometries(h, n, Codec::Jpeg);
                assert_eq!(g.len(), n);
                assert_eq!(
                    covered(&g),
                    h,
                    "JPEG must cover full height h={} n={}",
                    h,
                    n
                );
                assert_contiguous(&g);
            }
        }
    }

    /// Video geometry is one region of even height covering the whole frame except at most one
    /// trailing odd row, whatever the count asked for.
    #[test]
    fn a_video_frame_is_one_even_region() {
        for &h in &[64usize, 720, 721, 1080, 1081] {
            for &n in &[1usize, 2, 8] {
                let g = compute_stripe_geometries(h, n, Codec::H264);
                assert_eq!(g, vec![(0, h & !1)], "h={h} n={n}");
            }
        }
    }

    /// The JPEG stripes a WebSockets session sends by default hand BGRA to libjpeg-turbo, which
    /// subsamples chroma itself, so the tile is held to the same neutral chroma there.
    #[test]
    fn the_jpeg_path_sites_chroma_at_the_block_center() {
        use super::Codec;
        use crate::webcam::decode::new_decoder;
        let (w, h) = (64usize, 64usize);
        let bgra = crate::encoders::chroma_siting::bgra(w, h);
        let mut comp = turbojpeg::Compressor::new().expect("turbojpeg compressor");
        comp.set_quality(90).expect("quality");
        let img = turbojpeg::Image {
            pixels: &bgra[..],
            width: w,
            pitch: w * 4,
            height: h,
            format: turbojpeg::PixelFormat::BGRA,
        };
        let jpeg = comp.compress_to_vec(img).expect("compress");
        let mut dec = new_decoder(Codec::Jpeg).expect("jpeg decoder");
        assert!(
            dec.decode(&jpeg).expect("decode"),
            "the stripe decoded nothing"
        );
        let worst = crate::encoders::chroma_siting::worst(&dec.frame().expect("frame"));
        assert!(worst <= 4.0, "JPEG chroma sits {worst:.1} off neutral");
    }

    /// A 10-bit x264 session takes and reports quantizers on the scale an 8-bit one does: the
    /// rate factor's first frame reads the same quantizer at either depth, and a key frame held
    /// at a coarse quantizer comes out as small.
    #[cfg(feature = "gpl")]
    #[test]
    fn x264_quantizers_keep_their_scale_at_ten_bits() {
        use super::H264EncoderWrapper;
        if !H264EncoderWrapper::ten_bit() {
            println!("this libx264 was built for 8 bits alone; nothing to check");
            return;
        }
        let (w, h) = (640usize, 360usize);
        let mut seed = 7u32;
        let mut noise = |n: usize, amplitude: u32, base: u32| -> Vec<u32> {
            (0..n)
                .map(|_| {
                    seed ^= seed << 13;
                    seed ^= seed >> 17;
                    seed ^= seed << 5;
                    base + seed % amplitude
                })
                .collect()
        };
        let (luma, chroma) = (noise(w * h, 60, 90), noise(w * h / 4, 20, 118));
        let mut seen = Vec::new();
        for depth in [8u32, 10] {
            let plane = |samples: &[u32]| -> Vec<u8> {
                if depth == 10 {
                    samples
                        .iter()
                        .flat_map(|s| ((s * 4) as u16).to_le_bytes())
                        .collect()
                } else {
                    samples.iter().map(|s| *s as u8).collect()
                }
            };
            let (y, c) = (plane(&luma), plane(&chroma));
            let bytes = (depth as usize).div_ceil(8);
            let mut enc = H264EncoderWrapper::with_depth(
                w as i32, h as i32, 25, false, depth, 30.0, 1, false, 0, 0, 0, 0, 0,
            )
            .expect("x264 init");
            let encode = |enc: &mut H264EncoderWrapper, id: u16| {
                let mut out = Vec::new();
                assert!(enc.encode_with_headers(
                    &y,
                    &c,
                    &c,
                    (w * bytes) as i32,
                    (w / 2 * bytes) as i32,
                    (w / 2 * bytes) as i32,
                    id,
                    true,
                    true,
                    &mut out,
                ));
                out.len()
            };
            encode(&mut enc, 0);
            let rate_factor_qp = enc.last_qp().expect("a quantizer");
            enc.hold_quantizer(45);
            seen.push((rate_factor_qp, encode(&mut enc, 1)));
        }
        let ((qp8, held8), (qp10, held10)) = (seen[0], seen[1]);
        assert!(
            qp8.abs_diff(qp10) <= 2,
            "rate factor quantizers {qp8} and {qp10}"
        );
        assert!(
            held10 < 2 * held8,
            "held key frames of {held8} and {held10} bytes"
        );
    }

    /// A 10-bit x264 session declares High 10, or High 4:4:4 Predictive, and codes the
    /// 16-bit planes it is handed.
    #[cfg(feature = "gpl")]
    #[test]
    fn x264_codes_ten_bits() {
        use super::H264EncoderWrapper;
        if !H264EncoderWrapper::ten_bit() {
            println!("this libx264 was built for 8 bits alone; nothing to check");
            return;
        }
        let (w, h) = (64usize, 64usize);
        for (i444, profile) in [(false, 110u8), (true, 244u8)] {
            let mut enc = H264EncoderWrapper::with_depth(
                w as i32, h as i32, 25, i444, 10, 30.0, 1, false, 0, 0, 0, 0, 0,
            )
            .expect("x264 init");
            assert_eq!(enc.bit_depth, 10);
            let (cw, ch) = if i444 { (w, h) } else { (w / 2, h / 2) };
            let planes = [
                vec![400u16; w * h],
                vec![512u16; cw * ch],
                vec![600u16; cw * ch],
            ];
            let [y, u, v] = planes.each_ref().map(|p| super::sample_bytes(p));
            let mut out = Vec::new();
            assert!(enc.encode_with_headers(
                y,
                u,
                v,
                (w * 2) as i32,
                (cw * 2) as i32,
                (cw * 2) as i32,
                0,
                true,
                true,
                &mut out,
            ));
            let sps = crate::encoders::codec::annexb_nals(&out)
                .find(|n| n[0] & 0x1f == 7)
                .expect("a sequence parameter set");
            assert_eq!(sps[1], profile, "the profile declared");
        }
    }

    /// An NV12 picture laid out as x264 asks is encoded where it lies, reading through the next
    /// encode the picture before (`held_input`), and codes the stream the same planes copied
    /// as I420 code, across a release.
    #[cfg(feature = "gpl")]
    #[test]
    #[cfg(x264_in_place)]
    fn x264_encodes_an_nv12_picture_in_place_as_it_codes_a_copy() {
        use super::{H264EncoderWrapper, Nv12Planes, convert_to_nv12_mt, convert_to_yuv_mt};
        let (w, h) = (200usize, 120usize);
        let frames: Vec<Vec<u8>> = (0..6)
            .map(|f| {
                (0..w * h * 4)
                    .map(|i| {
                        let (x, y) = ((i / 4) % w, (i / 4) / w);
                        ((x + 3 * f) * 7 + y * 3 + (i % 4) * 50) as u8
                    })
                    .collect()
            })
            .collect();
        let open = || {
            H264EncoderWrapper::new(w as i32, h as i32, 25, false, 30.0, 4, false, 0, 0, 0, 0)
                .expect("x264 init")
        };
        let (mut copied, mut in_place) = (open(), open());
        let mut pictures = [Nv12Planes::new(w, h), Nv12Planes::new(w, h)];
        assert!(
            pictures[0].in_place,
            "the linked libx264 lays out a picture to encode in place"
        );
        let layout = super::x264_input_layout(w, h).expect("layout");
        let align = codec_sys::x264::X264_IN_PLACE_ALIGN as usize;
        for p in &pictures {
            let (y, uv) = p.planes();
            assert!(
                (y.as_ptr().addr() - layout.offset[0]).is_multiple_of(align)
                    && (uv.as_ptr().addr() - layout.offset[1]).is_multiple_of(align),
                "each plane lies its layout offset into a buffer aligned as x264 asks"
            );
        }
        let (mut a, mut b) = (Vec::new(), Vec::new());
        for (n, bgra) in frames.iter().enumerate() {
            let (mut yp, mut up, mut vp) =
                (vec![0u8; w * h], vec![0u8; w * h / 4], vec![0u8; w * h / 4]);
            convert_to_yuv_mt(
                bgra,
                (w * 4) as u32,
                w,
                h,
                false,
                false,
                false,
                false,
                &mut yp,
                &mut up,
                &mut vp,
                (w, w / 2),
                1,
            )
            .unwrap();
            let mut out = Vec::new();
            assert!(copied.encode_with_headers(
                &yp,
                &up,
                &vp,
                w as i32,
                (w / 2) as i32,
                (w / 2) as i32,
                n as u16,
                false,
                true,
                &mut out,
            ));
            a.extend_from_slice(&out);

            let mb_w = w.div_ceil(16) * 16;
            let picture = &mut pictures[n % 2];
            let strides = (picture.stride[0], picture.stride[1]);
            let (y, uv) = picture.planes_mut();
            convert_to_nv12_mt(bgra, (w * 4) as u32, w, h, false, y, uv, strides, 2).unwrap();
            y[mb_w] = !y[w - 1];
            if n == 4 {
                in_place.release_input();
                assert_eq!(in_place.held_input(), None);
            }
            let picture = &pictures[n % 2];
            assert!(in_place.encode_nv12_with_headers(picture, n as u16, false, true, &mut out));
            b.extend_from_slice(&out);
            assert_eq!(in_place.held_input(), Some(picture.id()));
            let (y, _) = picture.planes();
            assert_eq!(
                y[mb_w],
                y[w - 1],
                "x264 padded the picture where it lies, past its last macroblock"
            );
        }
        assert!(a == b, "the stream the copy codes");
    }

    /// x264 copies only the macroblock runs a planar picture changed, whatever macroblock a
    /// run starts on and however wide it is: the 4:2:0 stream codes as the same pictures laid
    /// out in place, which x264 reads without copying, and 4:4:4 codes every frame. The
    /// AVX-512 copy stores whole 64-byte vectors, which a run narrower than that faulted on or
    /// zeroed the macroblocks after.
    #[cfg(feature = "gpl")]
    #[test]
    #[cfg(x264_in_place)]
    fn x264_copies_the_changed_runs_a_picture_starts_anywhere() {
        use super::{H264EncoderWrapper, Nv12Planes, convert_to_nv12_mt, convert_to_yuv_mt};
        // 40 macroblock columns, the last one 8 pixels wide.
        let (w, h) = (632usize, 64usize);
        let (cols, rows) = (w.div_ceil(16), h.div_ceil(16));
        // (row, first column, columns): every start modulo four, widths of one to twenty, one
        // run to the right edge; under half the picture, which x264 copies whole.
        let runs = [
            (0, 1, 1),
            (0, 6, 2),
            (0, 11, 3),
            (0, 16, 6),
            (0, 25, 1),
            (1, 2, 20),
            (2, 3, 1),
            (2, 8, 5),
            (2, 36, 4),
            (3, 0, 6),
        ];
        let changed = |col: usize, row: usize| {
            runs.iter()
                .any(|&(r, c, n)| r == row && (c..c + n).contains(&col))
        };
        let mut bgra: Vec<u8> = (0..w * h * 4)
            .map(|i| ((i / 4 % w) * 5 + (i / 4 / w) * 11 + (i % 4) * 60) as u8)
            .collect();
        let open = |i444| {
            H264EncoderWrapper::new(w as i32, h as i32, 25, i444, 30.0, 4, false, 0, 0, 0, 0)
                .expect("x264 init")
        };
        let (mut copied, mut in_place, mut full) = (open(false), open(false), open(true));
        let mut pictures = [Nv12Planes::new(w, h), Nv12Planes::new(w, h)];
        let (mut a, mut b) = (Vec::new(), Vec::new());
        for n in 0..12usize {
            if n > 0 {
                for (i, px) in bgra.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                    let (x, y) = (i % w, i / w);
                    if changed(x / 16, y / 16) {
                        px[..3].copy_from_slice(&[
                            (x * 3 + n * 40) as u8,
                            (y * 7 + n * 25) as u8,
                            (n * 50) as u8,
                        ]);
                    }
                }
            }
            let unchanged = || {
                (0..rows).flat_map(move |row| (0..cols).map(move |col| n > 0 && !changed(col, row)))
            };
            let mut out = Vec::new();
            for (enc, i444) in [(&mut copied, false), (&mut full, true)] {
                let cw = if i444 { w } else { w / 2 };
                let ch = if i444 { h } else { h / 2 };
                let (mut yp, mut up, mut vp) =
                    (vec![0u8; w * h], vec![0u8; cw * ch], vec![0u8; cw * ch]);
                convert_to_yuv_mt(
                    &bgra,
                    (w * 4) as u32,
                    w,
                    h,
                    false,
                    i444,
                    false,
                    false,
                    &mut yp,
                    &mut up,
                    &mut vp,
                    (w, cw),
                    1,
                )
                .unwrap();
                enc.constant_blocks(unchanged());
                assert!(
                    enc.encode_with_headers(
                        &yp, &up, &vp, w as i32, cw as i32, cw as i32, n as u16, false, true,
                        &mut out
                    ),
                    "frame {n} codes, 4:4:4 {i444}"
                );
                if !i444 {
                    a.extend_from_slice(&out);
                }
            }

            let picture = &mut pictures[n % 2];
            let strides = (picture.stride[0], picture.stride[1]);
            let (y, uv) = picture.planes_mut();
            convert_to_nv12_mt(&bgra, (w * 4) as u32, w, h, false, y, uv, strides, 1).unwrap();
            in_place.constant_blocks(unchanged());
            assert!(in_place.encode_nv12_with_headers(
                &pictures[n % 2],
                n as u16,
                false,
                true,
                &mut out
            ));
            b.extend_from_slice(&out);
        }
        assert!(a == b, "the stream the pictures laid out in place code");
    }
}

#[cfg(test)]
mod qp_bound_sweep {
    //! Invariants under test: the CBR QP clamp reaches libx264/OpenH264 (a max clamp must
    //! raise worst-case fidelity on rate-starved text at the cost of bitrate overshoot;
    //! a min clamp must cut spend on over-budgeted content) and defaults (0) leave the
    //! encoders' own behavior untouched. Each encoder is swept separately: the OpenH264
    //! sweep runs in every build (the crate is a dev-dependency), the x264 one needs `gpl`.
    #[cfg(feature = "gpl")]
    use super::H264EncoderWrapper;
    use crate::CaptureSettings;
    use crate::encoders::Codec;
    use crate::encoders::oh264::Openh264Encoder;
    use openh264::decoder::Decoder;
    use openh264::formats::YUVSource;

    const W: usize = 1280;
    const H: usize = 720;
    const FRAMES: usize = 60;

    /// Build a scrolling terminal-like luma frame: an 8x12 glyph grid seeded by an LCG and
    /// scrolled 4 px per frame — the worst case for screen-share rate control, with dense
    /// high-contrast detail (~40% lit pixels per glyph row) under full-frame motion.
    fn text_luma(frame: usize) -> Vec<u8> {
        let mut y = vec![18u8; W * H];
        let scroll = frame * 4;
        for row in 0..H {
            let srow = row + scroll;
            let cell_y = srow / 12;
            let in_glyph_y = srow % 12;
            if in_glyph_y >= 10 {
                continue;
            }
            for col in 0..W {
                let cell_x = col / 8;
                let in_glyph_x = col % 8;
                if in_glyph_x >= 7 {
                    continue;
                }
                let mut s = (cell_x as u32)
                    .wrapping_mul(2654435761)
                    .wrapping_add((cell_y as u32).wrapping_mul(40503))
                    .wrapping_add(1);
                s ^= s << 13;
                s ^= s >> 17;
                s ^= s << 5;
                if (s >> ((in_glyph_y * 3 + in_glyph_x) % 29)) & 1 == 1 {
                    y[row * W + col] = 224;
                }
            }
        }
        y
    }

    /// Encode `FRAMES` scrolling-text luma frames through the x264 session at the
    /// given rate-control settings (constant gray chroma), returning each frame's raw bitstream.
    #[cfg(feature = "gpl")]
    fn encode_x264(cbr: bool, kbps: i32, crf: i32, min_qp: i32, max_qp: i32) -> Vec<Vec<u8>> {
        let mut enc = H264EncoderWrapper::new(
            W as i32, H as i32, crf, false, 60.0, 4, cbr, kbps, 50, min_qp, max_qp,
        )
        .expect("x264 init");
        let u = vec![128u8; (W / 2) * (H / 2)];
        let v = vec![128u8; (W / 2) * (H / 2)];
        (0..FRAMES)
            .map(|i| {
                let y = text_luma(i);
                let mut out = Vec::new();
                enc.encode_with_headers(
                    &y,
                    &u,
                    &v,
                    W as i32,
                    (W / 2) as i32,
                    (W / 2) as i32,
                    i as u16,
                    i == 0,
                    true,
                    &mut out,
                );
                out
            })
            .collect()
    }

    /// The x264 stream declares the signal its input was converted with: the BT.709 matrix in
    /// both chroma formats, at full range for I444 and limited for I420.
    #[cfg(feature = "gpl")]
    #[test]
    fn x264_declares_the_conversion_matrix() {
        use crate::encoders::codec::annexb_nals;
        use crate::encoders::sps::read_color;
        use crate::webcam::decode::{ColorTags, Decoder as _, VideoDecoder};
        for (i444, want) in [
            (false, ColorTags::BT709_LIMITED),
            (true, ColorTags::BT709_FULL),
        ] {
            let (w, h) = (128usize, 96usize);
            let mut enc =
                H264EncoderWrapper::new(w as i32, h as i32, 25, i444, 30.0, 1, false, 0, 0, 0, 0)
                    .expect("x264 init");
            let (cw, ch) = if i444 { (w, h) } else { (w / 2, h / 2) };
            let y = vec![90u8; w * h];
            let u = vec![128u8; cw * ch];
            let v = vec![160u8; cw * ch];
            let mut out = Vec::new();
            assert!(enc.encode_with_headers(
                &y, &u, &v, w as i32, cw as i32, cw as i32, 0, true, true, &mut out
            ));
            let sps = annexb_nals(&out)
                .find(|n| n[0] & 0x1f == 7)
                .expect("an SPS");
            let declared = read_color(sps).map(|s| ColorTags {
                matrix: s.matrix,
                full_range: s.full_range,
            });
            assert_eq!(declared, Some(want), "i444={i444}");
            if !i444 {
                let mut dec = VideoDecoder::new(Codec::H264).expect("decoder");
                assert!(dec.decode(&out).expect("decode"));
                assert_eq!(dec.color_tags(), Some(want));
            }
        }
    }

    /// A session opens with `X264_ME_RANGE` unless its thread set another, which the sessions
    /// it opens afterwards take and those of other threads do not.
    #[cfg(feature = "gpl")]
    #[test]
    fn x264_opens_with_the_motion_range_its_thread_set() {
        use super::{X264_ME_RANGE, set_x264_me_range};
        let range = || {
            let enc = H264EncoderWrapper::new(64, 64, 25, false, 30.0, 1, false, 0, 0, 0, 0)
                .expect("x264 init");
            unsafe {
                let mut param: codec_sys::x264::x264_param_t = std::mem::zeroed();
                codec_sys::x264::x264_encoder_parameters(enc.encoder, &mut param);
                param.analyse.i_me_range
            }
        };
        assert_eq!(range(), X264_ME_RANGE);
        set_x264_me_range(16);
        assert_eq!(range(), 16);
        assert_eq!(std::thread::spawn(range).join().unwrap(), X264_ME_RANGE);
        set_x264_me_range(X264_ME_RANGE);
        assert_eq!(range(), X264_ME_RANGE);
    }

    /// A window dragged fast, its direction changing, is found where it went. No block's vector
    /// tells the next frame's, so the range has to span the change, and a narrower one codes
    /// the window as new pixels.
    #[cfg(feature = "gpl")]
    #[test]
    fn x264_finds_a_window_dragged_fast() {
        use super::{X264_ME_RANGE, set_x264_me_range};
        use crate::fixtures::{Canvas, changed_blocks, paint_video};
        use crate::pipeline::X11Pipeline;
        let (w, h) = (1920usize, 1080usize);
        let (window_w, window_h) = (960usize, 648usize);
        let window = Canvas::new(window_w, window_h);
        let mut desktop = vec![0; w * h * 4];
        paint_video(&mut desktop, w, (0, 0, w, h), 1);
        let coded = |range: i32| -> usize {
            set_x264_me_range(range);
            let mut pipeline = X11Pipeline::new(CaptureSettings {
                width: w as i32,
                height: h as i32,
                target_fps: 60.0,
                codec: Codec::H264,
                use_cpu: true,
                cpu_encode_threading: false,
                video_streaming_mode: true,
                video_cbr_mode: false,
                video_crf: 25,
                ..Default::default()
            });
            let (mut left, mut top) = (480usize, 216usize);
            let (mut frame, mut previous) = (desktop.clone(), vec![0; w * h * 4]);
            let mut bytes = 0;
            for (dx, dy) in [
                (0isize, 0isize),
                (92, 28),
                (-60, -88),
                (-96, 20),
                (30, 92),
                (94, -24),
                (-26, -94),
                (-92, 40),
                (64, 82),
                (88, -50),
                (-90, -34),
            ] {
                left = left.checked_add_signed(dx).unwrap();
                top = top.checked_add_signed(dy).unwrap();
                frame.copy_from_slice(&desktop);
                for (y, row) in window.bgra.chunks_exact(window_w * 4).enumerate() {
                    let at = ((top + y) * w + left) * 4;
                    frame[at..at + row.len()].copy_from_slice(row);
                }
                let changed = changed_blocks(&frame, &previous, w, h);
                previous.copy_from_slice(&frame);
                let stripes = pipeline.process_reported(&frame, w * 4, &changed);
                if (dx, dy) != (0, 0) {
                    bytes += stripes
                        .iter()
                        .map(|stripe| stripe.data.len())
                        .sum::<usize>();
                }
            }
            bytes
        };
        let (narrow, wide) = (coded(32), coded(X264_ME_RANGE));
        assert!(
            wide * 5 < narrow * 4,
            "{wide} bytes, {narrow} over 32 pixels"
        );
    }

    /// Adaptive UMH motion-range switching stays at full 64 px on every sudden fast window drag
    /// (large, medium, small, and ±124 px reversals), matching fixed 64 px bytes within <= 0.5%
    /// and never narrowing on drag frames.
    #[cfg(feature = "gpl")]
    #[test]
    fn x264_adaptive_me_range_matches_wide_on_fast_drags() {
        use super::{
            X264_ADAPTIVE_ME_NARROW, X264_ME_RANGE, reset_adaptive_me_stats,
            set_x264_adaptive_me_narrow, set_x264_me_range, take_adaptive_me_stats,
        };
        use crate::fixtures::{Canvas, changed_blocks, paint_video};
        use crate::pipeline::X11Pipeline;

        let (w, h) = (1920usize, 1080usize);
        let mut desktop = vec![0u8; w * h * 4];
        paint_video(&mut desktop, w, (0, 0, w, h), 1);
        let ehfd_moves: &[(isize, isize)] = &[
            (0, 0),
            (92, 28),
            (-60, -88),
            (-96, 20),
            (30, 92),
            (94, -24),
            (-26, -94),
        ];
        let fast_124_moves: &[(isize, isize)] = &[
            (0, 0),
            (120, 40),
            (-120, -40),
            (-110, 60),
            (110, -60),
            (124, -30),
            (-124, 30),
        ];

        for (label, win_w, win_h, moves) in [
            ("large", 960usize, 648usize, ehfd_moves),
            ("medium", 480, 320, ehfd_moves),
            ("small", 192, 128, ehfd_moves),
            ("fast124", 960, 648, fast_124_moves),
        ] {
            let window = Canvas::new(win_w, win_h);
            let run = |narrow: i32| -> (usize, u64, u64) {
                set_x264_me_range(X264_ME_RANGE);
                set_x264_adaptive_me_narrow(narrow);
                reset_adaptive_me_stats();
                let mut pipeline = X11Pipeline::new(CaptureSettings {
                    width: w as i32,
                    height: h as i32,
                    target_fps: 60.0,
                    codec: Codec::H264,
                    use_cpu: true,
                    cpu_encode_threading: false,
                    video_streaming_mode: true,
                    video_cbr_mode: false,
                    video_crf: 25,
                    ..Default::default()
                });
                let (mut left, mut top) = ((w - win_w) / 2, (h - win_h) / 2);
                let (mut frame, mut prev) = (desktop.clone(), vec![0u8; w * h * 4]);
                let mut bytes = 0usize;
                for &(dx, dy) in moves {
                    left = left.checked_add_signed(dx).unwrap();
                    top = top.checked_add_signed(dy).unwrap();
                    frame.copy_from_slice(&desktop);
                    for (y, row) in window.bgra.chunks_exact(win_w * 4).enumerate() {
                        let at = ((top + y) * w + left) * 4;
                        frame[at..at + row.len()].copy_from_slice(row);
                    }
                    let changed = changed_blocks(&frame, &prev, w, h);
                    prev.copy_from_slice(&frame);
                    let stripes = pipeline.process_reported(&frame, w * 4, &changed);
                    if (dx, dy) != (0, 0) {
                        bytes += stripes.iter().map(|s| s.data.len()).sum::<usize>();
                    }
                }
                let (n, wi) = take_adaptive_me_stats();
                (bytes, n, wi)
            };
            let (fixed64, _, _) = run(0);
            let (adapt24, narrow_frames, wide_frames) = run(X264_ADAPTIVE_ME_NARROW);
            set_x264_adaptive_me_narrow(X264_ADAPTIVE_ME_NARROW);
            assert_eq!(
                narrow_frames, 0,
                "{label} drag narrowed unexpectedly: narrow={narrow_frames}, wide={wide_frames}"
            );
            assert!(
                wide_frames >= moves.len() as u64,
                "{label} drag did not record wide frames: wide={wide_frames}"
            );
            assert!(
                adapt24 * 200 <= fixed64 * 201,
                "{label} drag regressed: adapt24={adapt24}B vs fixed64={fixed64}B"
            );
        }
    }

    /// Adaptive UMH motion-range switching narrows to 24 px on >= 80% of full-screen video and
    /// steady scroll frames once motion locks, and immediately widens on a fast window dragged
    /// into a newly exposed scroll border strip.
    #[cfg(feature = "gpl")]
    #[test]
    fn x264_adaptive_me_range_narrows_on_video_and_scroll() {
        use super::{
            X264_ADAPTIVE_ME_NARROW, X264_ME_RANGE, reset_adaptive_me_stats,
            set_x264_adaptive_me_narrow, set_x264_me_range, take_adaptive_me_stats,
        };
        use crate::fixtures::{Canvas, changed_blocks, paint_video};
        use crate::pipeline::X11Pipeline;

        let (w, h) = (1280usize, 720usize);
        set_x264_me_range(X264_ME_RANGE);
        set_x264_adaptive_me_narrow(X264_ADAPTIVE_ME_NARROW);

        reset_adaptive_me_stats();
        let mut pipeline = X11Pipeline::new(CaptureSettings {
            width: w as i32,
            height: h as i32,
            target_fps: 60.0,
            codec: Codec::H264,
            use_cpu: true,
            cpu_encode_threading: false,
            video_streaming_mode: true,
            video_cbr_mode: true,
            video_bitrate_kbps: 8000,
            video_crf: 25,
            ..Default::default()
        });
        let (mut frame, mut prev) = (vec![0u8; w * h * 4], vec![0u8; w * h * 4]);
        for t in 0..25 {
            paint_video(&mut frame, w, (0, 0, w, h), t);
            let changed = changed_blocks(&frame, &prev, w, h);
            prev.copy_from_slice(&frame);
            let _ = pipeline.process_reported(&frame, w * 4, &changed);
        }
        let (narrow_v, wide_v) = take_adaptive_me_stats();
        assert!(
            narrow_v * 100 >= (narrow_v + wide_v) * 80,
            "video narrow admission too low: narrow={narrow_v}, wide={wide_v}"
        );

        reset_adaptive_me_stats();
        let canvas = Canvas::new(w, h * 4);
        let mut pipeline = X11Pipeline::new(CaptureSettings {
            width: w as i32,
            height: h as i32,
            target_fps: 60.0,
            codec: Codec::H264,
            use_cpu: true,
            cpu_encode_threading: false,
            video_streaming_mode: true,
            video_cbr_mode: false,
            video_crf: 25,
            ..Default::default()
        });
        prev.fill(0);
        for t in 0..25 {
            canvas.frame(&mut frame, h, t * 40, false);
            let changed = changed_blocks(&frame, &prev, w, h);
            prev.copy_from_slice(&frame);
            let _ = pipeline.process_reported(&frame, w * 4, &changed);
        }
        let (narrow_s, wide_s) = take_adaptive_me_stats();
        assert!(
            narrow_s * 100 >= (narrow_s + wide_s) * 80,
            "scroll narrow admission too low: narrow={narrow_s}, wide={wide_s}"
        );

        let win = Canvas::new(320, 120);
        let desktop = frame.clone();
        let mut composite = |left: usize, top: usize| {
            frame.copy_from_slice(&desktop);
            for (y, row) in win.bgra.as_chunks::<{ 320 * 4 }>().0.iter().enumerate() {
                let at = ((top + y) * w + left) * 4;
                frame[at..at + row.len()].copy_from_slice(row);
            }
            let changed = changed_blocks(&frame, &prev, w, h);
            prev.copy_from_slice(&frame);
            let _ = pipeline.process_reported(&frame, w * 4, &changed);
        };
        composite(200, 100);
        reset_adaptive_me_stats();
        composite(200, 0);
        let (border_narrow, border_wide) = take_adaptive_me_stats();
        assert_eq!(
            (border_narrow, border_wide),
            (0, 1),
            "fast drag into scroll border strip must widen on frame t"
        );
    }

    /// Adaptive UMH motion-range classification handles 4:4:4 pipeline sessions and 10-bit
    /// (`> 8`-bit LE `u16` luma with padded byte stride via `box_avg_8x8_high`) at capture
    /// resolutions `>= 96x96`, narrowing on steady frames and widening on a 96 px jump.
    #[cfg(feature = "gpl")]
    #[test]
    fn x264_adaptive_me_range_handles_10bit_and_444() {
        use super::{
            AdaptiveMeRange, LumaFrame, X264_ADAPTIVE_ME_NARROW, X264_ME_RANGE,
            reset_adaptive_me_stats, set_x264_adaptive_me_narrow, set_x264_me_range,
            take_adaptive_me_stats,
        };
        use crate::fixtures::{Canvas, changed_blocks};
        use crate::pipeline::X11Pipeline;

        let (w, h) = (320usize, 192usize);
        let canvas = Canvas::new(w, h * 2);
        let window = Canvas::new(128, 80);
        let mut desktop = vec![0u8; w * h * 4];
        canvas.frame(&mut desktop, h, 0, false);

        set_x264_me_range(X264_ME_RANGE);
        set_x264_adaptive_me_narrow(X264_ADAPTIVE_ME_NARROW);
        reset_adaptive_me_stats();
        let mut pipeline = X11Pipeline::new(CaptureSettings {
            width: w as i32,
            height: h as i32,
            target_fps: 60.0,
            codec: Codec::H264,
            use_cpu: true,
            cpu_encode_threading: false,
            video_fullcolor: true,
            video_streaming_mode: true,
            video_cbr_mode: false,
            video_crf: 25,
            ..Default::default()
        });
        let (mut frame, mut prev) = (vec![0u8; w * h * 4], vec![0u8; w * h * 4]);
        for t in 0..5 {
            frame.copy_from_slice(&desktop);
            let top = 48 + t * 2;
            for (y, row) in window.bgra.as_chunks::<{ 128 * 4 }>().0.iter().enumerate() {
                let at = ((top + y) * w + 64) * 4;
                frame[at..at + row.len()].copy_from_slice(row);
            }
            let changed = changed_blocks(&frame, &prev, w, h);
            prev.copy_from_slice(&frame);
            let stripes = pipeline.process_reported(&frame, w * 4, &changed);
            assert!(
                !stripes.is_empty(),
                "8bit_444: frame {t} produced no output"
            );
        }
        let (narrow_steady, wide_steady) = take_adaptive_me_stats();
        assert!(
            narrow_steady >= 3,
            "8bit_444: steady motion should narrow: narrow={narrow_steady}, wide={wide_steady}"
        );

        reset_adaptive_me_stats();
        frame.copy_from_slice(&desktop);
        for (y, row) in window.bgra.as_chunks::<{ 128 * 4 }>().0.iter().enumerate() {
            let at = ((48 + y) * w + 160) * 4;
            frame[at..at + row.len()].copy_from_slice(row);
        }
        let changed = changed_blocks(&frame, &prev, w, h);
        let stripes = pipeline.process_reported(&frame, w * 4, &changed);
        assert!(
            !stripes.is_empty(),
            "8bit_444: jump frame produced no output"
        );
        let (narrow_jump, wide_jump) = take_adaptive_me_stats();
        assert_eq!(
            (narrow_jump, wide_jump),
            (0, 1),
            "8bit_444: 96 px jump must widen to base_range"
        );

        let stride10 = w * 2 + 16;
        let to_10bit_luma = |bgra: &[u8]| -> Vec<u8> {
            let mut y10 = vec![0u8; stride10 * h];
            for row in 0..h {
                let src = &bgra[row * w * 4..(row + 1) * w * 4];
                let dst = &mut y10[row * stride10..row * stride10 + w * 2];
                for x in 0..w {
                    let b = u32::from(src[x * 4]);
                    let g = u32::from(src[x * 4 + 1]);
                    let r = u32::from(src[x * 4 + 2]);
                    let y8 = ((66 * r + 129 * g + 25 * b + 128) >> 8) + 16;
                    let sample = ((y8.min(255) << 2) as u16).to_le_bytes();
                    dst[x * 2] = sample[0];
                    dst[x * 2 + 1] = sample[1];
                }
            }
            y10
        };
        let compose = |left: usize, top: usize| -> Vec<u8> {
            let mut buf = desktop.clone();
            for (y, row) in window.bgra.as_chunks::<{ 128 * 4 }>().0.iter().enumerate() {
                let at = ((top + y) * w + left) * 4;
                buf[at..at + row.len()].copy_from_slice(row);
            }
            to_10bit_luma(&buf)
        };
        let mut cls =
            AdaptiveMeRange::new(w as i32, h as i32, X264_ME_RANGE, X264_ADAPTIVE_ME_NARROW);
        let f0 = compose(64, 48);
        assert_eq!(
            cls.classify(&LumaFrame {
                y_plane: &f0,
                stride: stride10,
                bit_depth: 10,
                mb_info: &[],
                is_idr: true,
            }),
            X264_ME_RANGE
        );
        let f1 = compose(64, 50);
        assert_eq!(
            cls.classify(&LumaFrame {
                y_plane: &f1,
                stride: stride10,
                bit_depth: 10,
                mb_info: &[],
                is_idr: false,
            }),
            X264_ADAPTIVE_ME_NARROW,
            "10-bit steady 2 px shift must narrow via box_avg_8x8_high"
        );
        let f2 = compose(160, 50);
        assert_eq!(
            cls.classify(&LumaFrame {
                y_plane: &f2,
                stride: stride10,
                bit_depth: 10,
                mb_info: &[],
                is_idr: false,
            }),
            X264_ME_RANGE,
            "10-bit 96 px jump must widen via box_avg_8x8_high"
        );
    }

    /// x264 is opened at the capture's rate as the fraction it names, its SPS declares that
    /// rate, and a session moved to another rate holds that one as its fraction too.
    #[cfg(feature = "gpl")]
    #[test]
    fn x264_takes_the_frame_rate_as_its_fraction() {
        use crate::encoders::frame_rate::FrameRate;
        use crate::encoders::sps::h264_timing;
        let (w, h) = (64usize, 64usize);
        let (y, uv) = (vec![90u8; w * h], vec![128u8; w * h / 4]);
        for (num, den) in [(60000u32, 1001u32), (120000, 1001), (144000, 1001), (60, 1)] {
            let mut enc = H264EncoderWrapper::new(
                w as i32,
                h as i32,
                25,
                false,
                f64::from(num) / f64::from(den),
                1,
                true,
                4000,
                100,
                0,
                0,
            )
            .expect("x264 init");
            let param = unsafe {
                let mut param: codec_sys::x264::x264_param_t = std::mem::zeroed();
                codec_sys::x264::x264_encoder_parameters(enc.encoder, &mut param);
                param
            };
            assert_eq!((param.i_fps_num, param.i_fps_den), (num, den));
            let mut out = Vec::new();
            assert!(enc.encode_with_headers(
                &y,
                &uv,
                &uv,
                w as i32,
                (w / 2) as i32,
                (w / 2) as i32,
                0,
                true,
                true,
                &mut out
            ));
            assert_eq!(
                h264_timing(&out),
                Some((den, 2 * num)),
                "{num}/{den}: the SPS declares the rate"
            );
        }
        let mut enc = H264EncoderWrapper::new(
            w as i32, h as i32, 25, false, 60.0, 1, true, 4000, 100, 0, 0,
        )
        .expect("x264 init");
        enc.reconfigure_rate(4000, 100, 60000.0 / 1001.0);
        assert_eq!(
            enc.current_fps,
            FrameRate {
                num: 60000,
                den: 1001
            },
            "60 fps moved to 59.94"
        );
    }

    /// The color chart, converted by the host path and encoded by x264, decodes back to the
    /// color that was painted when the BT.709 the stream declares is inverted — the check a
    /// client's presentation path performs on every frame, here with no browser in the way.
    #[cfg(feature = "gpl")]
    #[test]
    fn x264_paints_the_chart_it_converts() {
        use super::convert_to_yuv_mt;
        use crate::encoders::chroma_siting::{BT709, chart_bgra, chart_error};
        use crate::webcam::decode::{Decoder as _, VideoDecoder};
        let (w, h) = (256usize, 128usize);
        let bgra = chart_bgra(w, h);
        let (mut y, mut u, mut v) = (vec![0u8; w * h], vec![0u8; w * h / 4], vec![0u8; w * h / 4]);
        convert_to_yuv_mt(
            &bgra,
            (w * 4) as u32,
            w,
            h,
            false,
            false,
            false,
            false,
            &mut y,
            &mut u,
            &mut v,
            (w, w / 2),
            4,
        )
        .expect("convert");
        let mut enc =
            H264EncoderWrapper::new(w as i32, h as i32, 20, false, 30.0, 1, false, 0, 0, 0, 0)
                .expect("x264 init");
        let mut out = Vec::new();
        assert!(enc.encode_with_headers(
            &y,
            &u,
            &v,
            w as i32,
            (w / 2) as i32,
            (w / 2) as i32,
            0,
            true,
            true,
            &mut out
        ));
        let mut dec = VideoDecoder::new(Codec::H264).expect("decoder");
        assert!(dec.decode(&out).expect("decode"));
        let worst = chart_error(&dec.frame().expect("frame"), BT709);
        println!("[chart] x264: worst |dRGB| {worst:.1}");
        assert!(
            worst <= 12.0,
            "the software H.264 path paints {worst:.1} off the chart"
        );
    }

    /// Every x264 session bounds reordering at zero, 4:2:0 and 4:4:4, at a constant quantizer
    /// and a constant rate.
    #[cfg(feature = "gpl")]
    #[test]
    fn x264_bounds_reordering_at_zero() {
        use crate::encoders::sps::fixtures::assert_no_reorder;
        for (fullcolor, cbr) in [(false, false), (false, true), (true, false), (true, true)] {
            let mut enc = H264EncoderWrapper::new(
                W as i32, H as i32, 20, fullcolor, 60.0, 4, cbr, 8000, 0, 0, 0,
            )
            .expect("x264 init");
            let chroma = if fullcolor { W * H } else { W * H / 4 };
            let (u, v) = (vec![128u8; chroma], vec![128u8; chroma]);
            let stride = if fullcolor { W } else { W / 2 } as i32;
            let mut out = Vec::new();
            assert!(enc.encode_with_headers(
                &text_luma(0),
                &u,
                &v,
                W as i32,
                stride,
                stride,
                0,
                true,
                true,
                &mut out
            ));
            assert_no_reorder(&out, &format!("x264 fullcolor {fullcolor} cbr {cbr}"));
        }
    }

    /// A capped CRF's key frame costs at most two encodes, the first of a session measuring
    /// itself and coding once more aimed into the bucket, and one after a key frame before it,
    /// aimed from the start: each within the buffer.
    #[cfg(feature = "gpl")]
    #[test]
    fn x264_capped_crf_codes_a_key_frame_in_at_most_two_encodes() {
        const VBV_KBIT: i32 = 1500;
        let (u, v) = (vec![128u8; W * H / 4], vec![128u8; W * H / 4]);
        let mut enc = H264EncoderWrapper::new(
            W as i32, H as i32, 12, false, 60.0, 4, false, 8000, VBV_KBIT, 0, 0,
        )
        .expect("x264 init");
        let key = |enc: &mut H264EncoderWrapper, i: usize| {
            let before = enc.encodes;
            let mut out = Vec::new();
            assert!(enc.encode_with_headers(
                &text_luma(i),
                &u,
                &v,
                W as i32,
                (W / 2) as i32,
                (W / 2) as i32,
                i as u16,
                true,
                true,
                &mut out
            ));
            (enc.encodes - before, out.len() * 8)
        };
        let (first, first_bits) = key(&mut enc, 0);
        for _ in 0..120 {
            enc.idle(&CaptureSettings {
                video_bitrate_kbps: 8000,
                video_vbv_multiplier: f64::from(VBV_KBIT) * 1000.0 / (8_000_000.0 / 60.0),
                target_fps: 60.0,
                ..Default::default()
            });
        }
        let (later, later_bits) = key(&mut enc, 1);
        println!("first key: {first} encodes, {first_bits} bits; later: {later}, {later_bits}");
        assert!(first <= 2, "the first key frame took {first} encodes");
        assert_eq!(later, 1, "a later key frame took {later} encodes");
        assert!(first_bits <= VBV_KBIT as usize * 1000 && later_bits <= VBV_KBIT as usize * 1000);
    }

    /// A CRF session given a VBV codes its key frame within the buffer, where the same session
    /// without one codes it at whatever size the rate factor asks.
    #[cfg(feature = "gpl")]
    #[test]
    fn x264_crf_bounds_a_key_frame_by_its_vbv() {
        const VBV_KBIT: i32 = 1500;
        let key = |vbv_kbit: i32| {
            let mut enc = H264EncoderWrapper::new(
                W as i32, H as i32, 12, false, 60.0, 4, false, 8000, vbv_kbit, 0, 0,
            )
            .expect("x264 init");
            let (u, v) = (vec![128u8; W * H / 4], vec![128u8; W * H / 4]);
            let mut out = Vec::new();
            assert!(enc.encode_with_headers(
                &text_luma(0),
                &u,
                &v,
                W as i32,
                (W / 2) as i32,
                (W / 2) as i32,
                0,
                true,
                true,
                &mut out
            ));
            out.len() * 8
        };
        let (uncapped, capped) = (key(0), key(VBV_KBIT));
        assert!(
            capped <= VBV_KBIT as usize * 1000,
            "a {capped}-bit key frame overflows the {VBV_KBIT} kbit buffer"
        );
        assert!(
            uncapped > 2 * capped,
            "the uncapped key frame ({uncapped} bits) is not the rate factor's own"
        );
    }

    /// A capped CRF session its content starves overshoots the buffer rather than code past
    /// quantizer 51, where x264 forces skips that leave rows frozen on old content.
    #[cfg(feature = "gpl")]
    #[test]
    fn x264_capped_crf_codes_no_quantizer_past_51() {
        let mut enc =
            H264EncoderWrapper::new(W as i32, H as i32, 23, false, 60.0, 4, false, 300, 10, 0, 0)
                .expect("x264 init");
        let (u, v) = (vec![128u8; W * H / 4], vec![128u8; W * H / 4]);
        let mut worst = 0;
        for i in 0..FRAMES {
            let mut out = Vec::new();
            enc.encode_with_headers(
                &text_luma(i),
                &u,
                &v,
                W as i32,
                (W / 2) as i32,
                (W / 2) as i32,
                i as u16,
                i == 0,
                true,
                &mut out,
            );
            worst = worst.max(enc.last_qp().unwrap_or(0));
        }
        assert!(worst <= 51, "a starved capped CRF coded quantizer {worst}");
    }

    /// A constant-rate session on a still screen of text after a scroll says the quantizer its
    /// rows were coded at: at 1 Mbit/s at 720p x264 plans its frames at 17 while its row-level
    /// control holds every row at 51, coding nothing, so a frame said to be that fine holds a
    /// picture that fine.
    #[cfg(feature = "gpl")]
    #[test]
    fn x264_says_the_quantizer_a_still_screens_rows_were_coded_at() {
        const KBPS: i32 = 1000;
        const SCROLL: usize = 30;
        const STILL: usize = 300;
        const PAINT_QP: u32 = 18;
        let mut enc = H264EncoderWrapper::new(
            W as i32,
            H as i32,
            25,
            false,
            60.0,
            4,
            true,
            KBPS,
            KBPS * 4 / 60,
            0,
            0,
        )
        .expect("x264 init");
        let (u, v) = (vec![128u8; W * H / 4], vec![128u8; W * H / 4]);
        let still = text_luma(SCROLL);
        let mut dec = Decoder::new().expect("decoder");
        let mut picture = vec![0u8; W * H];
        let mut misread = Vec::new();
        for i in 0..SCROLL + STILL {
            let y = if i < SCROLL {
                text_luma(i)
            } else {
                still.clone()
            };
            let mut out = Vec::new();
            enc.encode_with_headers(
                &y,
                &u,
                &v,
                W as i32,
                (W / 2) as i32,
                (W / 2) as i32,
                i as u16,
                i == 0,
                true,
                &mut out,
            );
            if let Some(img) = dec.decode(&out).expect("decode") {
                let stride = img.strides().0;
                for r in 0..H {
                    picture[r * W..r * W + W].copy_from_slice(&img.y()[r * stride..r * stride + W]);
                }
            }
            let psnr = mean_psnr(std::slice::from_ref(&picture), std::slice::from_ref(&still));
            if i >= SCROLL && enc.last_qp().is_some_and(|q| q <= PAINT_QP) && psnr < 40.0 {
                misread.push((i, enc.last_qp(), out.len(), psnr as i32));
            }
        }
        assert!(
            misread.is_empty(),
            "frames said to be at the paint-over quantizer: {:?}",
            &misread[..misread.len().min(8)]
        );
    }

    /// A constant-rate session refines a still screen of text after a scroll in a cleanup's
    /// buffer at 60 fps: in four frames x264's row-level control prices every row at its whole
    /// intra cost against a slice's share and codes none, leaving 720p at 1 Mbit/s at 12 dB,
    /// where in 0.2 s it reaches 39 dB in ten seconds.
    #[cfg(feature = "gpl")]
    #[test]
    fn x264_refines_a_still_screen_after_a_scroll_in_a_cleanups_buffer() {
        const KBPS: i32 = 1000;
        const SCROLL: usize = 30;
        const STILL: usize = 600;
        let settings = CaptureSettings {
            target_fps: 60.0,
            ..Default::default()
        };
        let session_vbv =
            (crate::encoders::vbv_bits(KBPS as u32 * 1000, 60.0, 0.0, 0.0) / 1000) as i32;
        let mut enc = H264EncoderWrapper::new(
            W as i32,
            H as i32,
            25,
            false,
            60.0,
            4,
            true,
            KBPS,
            session_vbv,
            0,
            0,
        )
        .expect("x264 init");
        let (u, v) = (vec![128u8; W * H / 4], vec![128u8; W * H / 4]);
        let still = text_luma(SCROLL);
        let mut dec = Decoder::new().expect("decoder");
        let mut picture = vec![0u8; W * H];
        for i in 0..SCROLL + STILL {
            if i == SCROLL {
                enc.reconfigure_rate(KBPS, super::cleanup_vbv_kbit(&settings, KBPS), 60.0);
            }
            let y = if i < SCROLL {
                text_luma(i)
            } else {
                still.clone()
            };
            let mut out = Vec::new();
            enc.encode_with_headers(
                &y,
                &u,
                &v,
                W as i32,
                (W / 2) as i32,
                (W / 2) as i32,
                i as u16,
                i == 0,
                true,
                &mut out,
            );
            if let Some(img) = dec.decode(&out).expect("decode") {
                let stride = img.strides().0;
                for r in 0..H {
                    picture[r * W..r * W + W].copy_from_slice(&img.y()[r * stride..r * stride + W]);
                }
            }
        }
        let psnr = mean_psnr(std::slice::from_ref(&picture), std::slice::from_ref(&still));
        assert!(psnr > 35.0, "a still screen refined to {psnr:.1} dB");
    }

    /// A rate and a floor moved before the same frame both reach it: x264 stages a reconfigure on
    /// the parameters in force, which a second one read from the session would stage back over
    /// the first, leaving a cleanup's buffer unapplied while the floor beside it took.
    #[cfg(feature = "gpl")]
    #[test]
    fn x264_takes_a_rate_and_a_floor_moved_before_one_frame() {
        const KBPS: i32 = 1000;
        let session_vbv =
            (crate::encoders::vbv_bits(KBPS as u32 * 1000, 60.0, 0.0, 0.0) / 1000) as i32;
        let cleanup_vbv = session_vbv * 3 / 2;
        let mut enc = H264EncoderWrapper::new(
            W as i32,
            H as i32,
            25,
            false,
            60.0,
            4,
            true,
            KBPS,
            session_vbv,
            0,
            0,
        )
        .expect("x264 init");
        let (u, v) = (vec![128u8; W * H / 4], vec![128u8; W * H / 4]);
        let vbv_in_force = |enc: &H264EncoderWrapper| unsafe {
            let mut param: codec_sys::x264::x264_param_t = std::mem::zeroed();
            codec_sys::x264::x264_encoder_parameters(enc.encoder, &mut param);
            param.rc.i_vbv_buffer_size
        };
        for i in 0..2u16 {
            if i == 1 {
                enc.reconfigure_rate(KBPS, cleanup_vbv, 60.0);
                enc.reconfigure_floor(20);
            }
            let mut out = Vec::new();
            enc.encode_with_headers(
                &text_luma(usize::from(i)),
                &u,
                &v,
                W as i32,
                (W / 2) as i32,
                (W / 2) as i32,
                i,
                i == 0,
                true,
                &mut out,
            );
        }
        assert_eq!(
            vbv_in_force(&enc),
            cleanup_vbv,
            "the cleanup's buffer reached the frame"
        );
    }

    #[cfg(feature = "gpl")]
    #[test]
    fn x264_refines_blocks_below_a_floor_it_opened_with() {
        const KBPS: i32 = 100_000;
        const FLOOR: i32 = 18;
        const BELOW_FLOOR: f32 = -10.0;
        let session_vbv =
            (crate::encoders::vbv_bits(KBPS as u32 * 1000, 60.0, 0.0, 0.0) / 1000) as i32;
        let mut enc = H264EncoderWrapper::new(
            W as i32,
            H as i32,
            25,
            false,
            60.0,
            4,
            true,
            KBPS,
            session_vbv,
            FLOOR,
            0,
        )
        .expect("x264 init");
        let (u, v) = (vec![128u8; W * H / 4], vec![128u8; W * H / 4]);
        let mut ledger = crate::ledger::BlockLedger::new(W as i32, H as i32);
        ledger.frame([]);
        let plan = ledger.plan(0, usize::MAX, usize::MAX).expect("every block");
        let mut dec = Decoder::new().expect("decoder");
        for i in 0..FRAMES as u16 {
            if i > 0 {
                enc.refine_blocks(&plan, BELOW_FLOOR);
            }
            let mut out = Vec::new();
            assert!(
                enc.encode_with_headers(
                    &text_luma(usize::from(i)),
                    &u,
                    &v,
                    W as i32,
                    (W / 2) as i32,
                    (W / 2) as i32,
                    i,
                    i == 0,
                    true,
                    &mut out,
                ),
                "frame {i} coded nothing"
            );
            dec.decode(&out).expect("decode");
        }
    }

    /// A capped CRF session under a peak its picture never reaches codes every frame as the
    /// uncapped one does, byte for byte: the key frame that opens it and the frames after it, a
    /// scroll, the cleanup of the still screen after it at the paint-over quality, a key frame a
    /// client asks for in that cleanup, and the scroll after.
    #[cfg(feature = "gpl")]
    #[test]
    fn x264_capped_crf_codes_as_uncapped_under_a_peak_it_never_reaches() {
        use crate::encoders::codec::{FRAME_KEY, parse_video_type};
        let (w, h) = (W as i32, H as i32);
        let uncapped = CaptureSettings {
            width: w,
            height: h,
            codec: Codec::H264,
            target_fps: 60.0,
            video_crf: 25,
            video_paintover_crf: 18,
            use_paint_over_quality: true,
            video_bitrate_kbps: 8000,
            ..Default::default()
        };
        let capped = CaptureSettings {
            video_bitrate_kbps: 100_000,
            video_vbv_multiplier: crate::encoders::CAPPED_VBV_FRAMES,
            ..uncapped.clone()
        };
        let whole = [smithay::utils::Rectangle::new((0, 0).into(), (w, h).into())];
        let (mut a, mut b) = (Vec::new(), Vec::new());
        let (mut keys, mut cleanup) = (0, 0);
        for t in 0..150u16 {
            let still = (30..90).contains(&t);
            let at = if still {
                30
            } else if t < 30 {
                t
            } else {
                t - 60
            };
            let frame = crate::encoders::scrolled_text(W, H, at as usize);
            let changed: &[_] = if still { &[] } else { &whole };
            let key = t == 0 || t == 60;
            let one = super::encode_cpu(
                &mut a, &frame, w, h, changed, &uncapped, t, false, false, key,
            );
            let two =
                super::encode_cpu(&mut b, &frame, w, h, changed, &capped, t, false, false, key);
            assert_eq!(one.len(), two.len(), "frame {t} coded on one side only");
            for (x, y) in one.iter().zip(&two) {
                assert!(
                    x.data == y.data,
                    "frame {t}: {} bytes uncapped, {} capped",
                    x.data.len(),
                    y.data.len()
                );
                keys += usize::from(parse_video_type(x.data[1]).map(|(_, k)| k) == Some(FRAME_KEY));
                cleanup += usize::from(still);
            }
        }
        assert!(keys >= 2, "{keys} key frames");
        assert!(cleanup > 0, "the still screen was never cleaned up");
    }

    /// Code a 720p page through the stripe path: scrolled for `SCROLL` frames under a peak of
    /// `peak` kbps (0 uncapped), then held still under `then` kbps, the paint-over armed or not
    /// (`paint`), returning the decoded pictures, each frame's bytes, the key frames after the
    /// first, and whether coarse blocks are left (`BlockLedger::coarse`).
    #[cfg(feature = "gpl")]
    fn scroll_then_still(
        peak: i32,
        then: i32,
        frames: usize,
        paint: bool,
    ) -> (Vec<Vec<u8>>, Vec<usize>, usize, bool) {
        let peaks = |t: usize| if t <= 60 || peak == 0 { peak } else { then };
        scroll_then_still_under(&peaks, frames, paint)
    }

    /// `scroll_then_still` under the peak `peaks` names for each frame (0 uncapped throughout).
    #[cfg(feature = "gpl")]
    fn scroll_then_still_under(
        peaks: &dyn Fn(usize) -> i32,
        frames: usize,
        paint: bool,
    ) -> (Vec<Vec<u8>>, Vec<usize>, usize, bool) {
        use crate::encoders::codec::{FRAME_KEY, VIDEO_HEADER_LEN, parse_video_type};
        const SCROLL: usize = 60;
        let (w, h) = (W as i32, H as i32);
        let peak = peaks(0);
        let mut s = CaptureSettings {
            width: w,
            height: h,
            codec: Codec::H264,
            target_fps: 60.0,
            video_crf: 25,
            video_paintover_crf: 18,
            use_paint_over_quality: paint,
            video_bitrate_kbps: peak.max(8000),
            video_vbv_multiplier: if peak > 0 {
                crate::encoders::CAPPED_VBV_FRAMES
            } else {
                0.0
            },
            ..Default::default()
        };
        if peak > 0 {
            s.video_bitrate_kbps = peak;
        }
        let whole = [smithay::utils::Rectangle::new((0, 0).into(), (w, h).into())];
        let (mut stripes, mut stream, mut sizes, mut keys) =
            (Vec::new(), Vec::new(), Vec::new(), 0);
        for t in 0..frames {
            if peak > 0 {
                s.video_bitrate_kbps = peaks(t);
            }
            let frame = crate::encoders::scrolled_text(W, H, t.min(SCROLL));
            let changed: &[_] = if t <= SCROLL { &whole } else { &[] };
            let out = super::encode_cpu(
                &mut stripes,
                &frame,
                w,
                h,
                changed,
                &s,
                t as u16,
                false,
                false,
                t == 0,
            );
            let mut bytes = 0;
            for st in &out {
                keys += usize::from(
                    t > 0 && parse_video_type(st.data[1]).map(|(_, k)| k) == Some(FRAME_KEY),
                );
                bytes += st.data.len() - VIDEO_HEADER_LEN;
                stream.push(st.data[VIDEO_HEADER_LEN..].to_vec());
            }
            sizes.push(bytes);
        }
        let coarse = stripes
            .first()
            .is_some_and(|st: &super::StripeState| st.ledger.coarse());
        (decode_luma(&stream), sizes, keys, coarse)
    }

    /// The luma of the still page `scroll_then_still` ends on, as the stripe path converts it.
    #[cfg(feature = "gpl")]
    fn still_page_luma() -> Vec<u8> {
        crate::encoders::scrolled_text(W, H, 60)
            .as_chunks::<4>()
            .0
            .iter()
            .map(|px| (16.0 + f64::from(px[0]) * 219.0 / 255.0).round() as u8)
            .collect()
    }

    /// A capped CRF stripe its peak bound while the page scrolled codes the still page it
    /// leaves again once the peak lets go, without a key frame: every coarse block is refreshed
    /// once, and the page comes to within `NEAR_DB` of the uncapped session's quality. The
    /// refresh lands at 38.5-38.6 dB on any host; the uncapped rate factor's own result moves
    /// with the host's cores, which set x264's slice threads (37.9 dB on four, 38.6-38.8 on one
    /// to three).
    #[cfg(feature = "gpl")]
    #[test]
    fn x264_capped_crf_refreshes_what_it_coded_bound_once_its_peak_lets_go() {
        const NEAR_DB: f64 = 0.5;
        const FRAMES: usize = 200;
        let page = still_page_luma();
        let (plain, _, _, _) = scroll_then_still(0, 0, FRAMES, false);
        let (capped, sizes, keys, coarse) = scroll_then_still(300, 100_000, FRAMES, false);
        let psnr = |p: &[Vec<u8>]| mean_psnr(&p[p.len() - 1..], std::slice::from_ref(&page));
        let (a, b) = (psnr(&plain), psnr(&capped));
        let refreshing = sizes[61..].iter().filter(|&&n| n > 0).count();
        println!(
            "uncapped {a:.2} dB, capped and refreshed {b:.2} dB, {refreshing} frames sent while still"
        );
        assert_eq!(keys, 0, "a key frame");
        assert!(!coarse, "coarse blocks left");
        assert!(refreshing > 0, "nothing refreshed the still page");
        assert!(
            b >= a - NEAR_DB,
            "refreshed to {b:.2} dB against {a:.2} uncapped"
        );
    }

    /// A still page's paint-over cleanup runs on a capped CRF stripe whose peak let go as on an
    /// uncapped one, the refresh leaving it alone: the page comes to the paint-over quality.
    #[cfg(feature = "gpl")]
    #[test]
    fn x264_capped_crf_refresh_leaves_the_paint_over_to_run() {
        const FRAMES: usize = 300;
        let page = still_page_luma();
        let psnr = |p: &[Vec<u8>]| mean_psnr(&p[p.len() - 1..], std::slice::from_ref(&page));
        let (plain, _, _, _) = scroll_then_still(0, 0, FRAMES, true);
        let (capped, _, keys, coarse) = scroll_then_still(300, 100_000, FRAMES, true);
        let (a, b) = (psnr(&plain), psnr(&capped));
        println!("paint-over: uncapped {a:.2} dB, capped and refreshed {b:.2} dB");
        assert_eq!(keys, 0, "a key frame");
        assert!(!coarse, "coarse blocks left");
        assert!(
            b >= a - 0.5,
            "{b:.2} dB against the uncapped paint-over's {a:.2}"
        );
    }

    /// On a link that holds the peak low, the paint-over that falls due on the page the peak
    /// left coarse is owed to the still blocks and refreshed at its quality within the peak: no
    /// still frame past the bucket's room, and the page comes to the uncapped paint-over's
    /// quality.
    #[cfg(feature = "gpl")]
    #[test]
    fn x264_capped_crf_paints_over_within_the_peak() {
        const FRAMES: usize = 600;
        const THEN: i32 = 4000;
        let page = still_page_luma();
        let psnr = |p: &[Vec<u8>]| mean_psnr(&p[p.len() - 1..], std::slice::from_ref(&page));
        let (plain, plain_sizes, _, _) = scroll_then_still(0, 0, FRAMES, true);
        let (capped, sizes, keys, coarse) = scroll_then_still(300, THEN, FRAMES, true);
        let room =
            (crate::encoders::CAPPED_VBV_FRAMES * f64::from(THEN) * 1000.0 / 8.0 / 60.0) as usize;
        let still = &sizes[61..];
        let largest = still.iter().max().copied().unwrap_or(0);
        let sent = still.iter().filter(|&&n| n > 0).count();
        let bytes = |s: &[usize]| s[61..].iter().sum::<usize>();
        let (a, b) = (psnr(&plain), psnr(&capped));
        println!(
            "paint-over under {THEN} kbps: uncapped {a:.2} dB in {} bytes still, capped {b:.2} dB \
             in {sent} frames of {} bytes, the largest {largest} (room {room})",
            bytes(&plain_sizes),
            bytes(&sizes)
        );
        assert_eq!(keys, 0, "a key frame");
        assert!(!coarse, "coarse blocks left");
        assert!(
            largest <= room,
            "a still frame of {largest} bytes past the room"
        );
        assert!(
            b >= a - 0.5,
            "{b:.2} dB against the uncapped paint-over's {a:.2}"
        );
    }

    /// A capped CRF whose peak bound once, its page coded again at its own quality under a peak
    /// that took it, and then still under a peak that holds low: the paint-over the bucket's
    /// room cannot take in one frame is owed to the still blocks and refreshed at its quality
    /// within the peak, no still frame past the room, and the page comes to the uncapped
    /// paint-over's quality.
    #[cfg(feature = "gpl")]
    #[test]
    fn x264_capped_crf_holds_its_paint_over_to_the_room() {
        const FRAMES: usize = 600;
        const THEN: i32 = 4000;
        let page = still_page_luma();
        let psnr = |p: &[Vec<u8>]| mean_psnr(&p[p.len() - 1..], std::slice::from_ref(&page));
        let (plain, plain_sizes, _, _) = scroll_then_still(0, 0, FRAMES, true);
        let peaks = |t: usize| match t {
            0..5 => 300,
            5..=60 => 50_000,
            _ => THEN,
        };
        let (capped, sizes, keys, coarse) = scroll_then_still_under(&peaks, FRAMES, true);
        let room =
            (crate::encoders::CAPPED_VBV_FRAMES * f64::from(THEN) * 1000.0 / 8.0 / 60.0) as usize;
        let still = &sizes[61..];
        let largest = still.iter().max().copied().unwrap_or(0);
        let sent = still.iter().filter(|&&n| n > 0).count();
        let bytes = |s: &[usize]| s[61..].iter().sum::<usize>();
        let (a, b) = (psnr(&plain), psnr(&capped));
        println!(
            "paint-over under {THEN} kbps after a page coded at its own quality: uncapped {a:.2} \
             dB in {} bytes still, capped {b:.2} dB in {sent} frames of {} bytes, the largest \
             {largest} (room {room})",
            bytes(&plain_sizes),
            bytes(&sizes)
        );
        assert_eq!(keys, 0, "a key frame");
        assert!(!coarse, "coarse blocks left");
        assert!(
            largest <= room,
            "a still frame of {largest} bytes past the room"
        );
        assert!(
            b >= a - 0.5,
            "{b:.2} dB against the uncapped paint-over's {a:.2}"
        );
    }

    /// The refresh of a peak that let go on a slow link spreads over frames within the peak:
    /// the page's still frames average no more than it, and the refresh still ends.
    #[cfg(feature = "gpl")]
    #[test]
    fn x264_capped_crf_paces_its_refresh_within_the_peak() {
        const FRAMES: usize = 600;
        const THEN: i32 = 2000;
        let (_, sizes, keys, coarse) = scroll_then_still(300, THEN, FRAMES, false);
        let sent: Vec<usize> = sizes[61..].iter().copied().filter(|&n| n > 0).collect();
        let kbps =
            sizes[61..].iter().sum::<usize>() as f64 * 8.0 * 60.0 / (FRAMES - 61) as f64 / 1000.0;
        let largest = sent.iter().copied().max().unwrap_or(0);
        println!(
            "{} still frames sent, largest {largest} bytes, {kbps:.0} kbps under a {THEN} kbps peak",
            sent.len()
        );
        assert_eq!(keys, 0, "a key frame");
        assert!(!coarse, "the refresh did not end");
        assert!(
            kbps <= 1.1 * f64::from(THEN),
            "{kbps:.0} kbps under a {THEN} kbps peak"
        );
    }

    /// A refresh under way when the page moves again on a slow link lets the peak bind the
    /// moving frames as before: its frames on the still page each fit the bucket, and the scroll
    /// after runs within the peak. The scroll's first frame codes the page the bind left coarse
    /// again, past the bucket, as it does without a refresh (556 kB at quantizer 27; 702 kB at
    /// 20 after the refresh's frames, held at the session's quantizer, left x264's rate factor
    /// reading less complexity), and the peak binds from the next.
    #[cfg(feature = "gpl")]
    #[test]
    fn x264_capped_crf_refresh_yields_to_motion_within_the_peak() {
        use crate::encoders::codec::{FRAME_KEY, VIDEO_HEADER_LEN, parse_video_type};
        const THEN: i32 = 2000;
        let (w, h) = (W as i32, H as i32);
        let mut s = CaptureSettings {
            width: w,
            height: h,
            codec: Codec::H264,
            target_fps: 60.0,
            video_crf: 25,
            use_paint_over_quality: false,
            video_bitrate_kbps: 300,
            video_vbv_multiplier: crate::encoders::CAPPED_VBV_FRAMES,
            ..Default::default()
        };
        let whole = [smithay::utils::Rectangle::new((0, 0).into(), (w, h).into())];
        let (mut stripes, mut sizes, mut keys) = (Vec::new(), Vec::new(), 0);
        let mut refreshing = false;
        for t in 0..300usize {
            if t == 61 {
                s.video_bitrate_kbps = THEN;
            }
            // Scrolled, held still while the refresh starts, then scrolled again.
            let (at, moving) = match t {
                0..=60 => (t, true),
                61..=90 => (60, false),
                _ => (t - 30, true),
            };
            let frame = crate::encoders::scrolled_text(W, H, at);
            let changed: &[_] = if moving { &whole } else { &[] };
            let out = super::encode_cpu(
                &mut stripes,
                &frame,
                w,
                h,
                changed,
                &s,
                t as u16,
                false,
                false,
                t == 0,
            );
            let mut bytes = 0;
            for st in &out {
                keys += usize::from(
                    t > 0 && parse_video_type(st.data[1]).map(|(_, k)| k) == Some(FRAME_KEY),
                );
                bytes += st.data.len() - VIDEO_HEADER_LEN;
            }
            refreshing |= t == 90 && stripes[0].ledger.coarse();
            sizes.push(bytes);
        }
        let kbps = sizes[120..].iter().sum::<usize>() as f64 * 8.0 * 60.0 / 180.0 / 1000.0;
        let largest = sizes[61..=90].iter().copied().max().unwrap_or(0);
        let bucket = crate::encoders::vbv_bits(
            THEN as u32 * 1000,
            60.0,
            0.0,
            crate::encoders::CAPPED_VBV_FRAMES,
        ) as usize
            / 8;
        println!(
            "{kbps:.0} kbps under a {THEN} kbps peak, largest refreshing frame {largest} bytes \
             (bucket {bucket}), the scroll's first {} bytes",
            sizes[91]
        );
        assert_eq!(keys, 0, "a key frame");
        assert!(
            refreshing,
            "the refresh had ended before the page moved again"
        );
        assert!(
            kbps <= 1.1 * f64::from(THEN),
            "{kbps:.0} kbps under a {THEN} kbps peak"
        );
        assert!(
            largest <= bucket,
            "a {largest}-byte refreshing frame past the {bucket}-byte bucket"
        );
    }

    /// A capped CRF stripe whose peak binds refines nothing of its still half, so the moving half
    /// stays within the peak, paint-over armed or not.
    #[cfg(feature = "gpl")]
    #[test]
    fn x264_capped_crf_refines_nothing_while_its_peak_binds() {
        use crate::CaptureSettings;
        const KBPS: i32 = 1500;
        let (w, h) = (W as i32, H as i32);
        let settings = CaptureSettings {
            width: w,
            height: h,
            codec: Codec::H264,
            target_fps: 60.0,
            video_crf: 25,
            video_paintover_crf: 18,
            use_paint_over_quality: true,
            video_bitrate_kbps: KBPS,
            video_vbv_multiplier: crate::encoders::CAPPED_VBV_FRAMES,
            ..Default::default()
        };
        let still = crate::encoders::scrolled_text(W, H, 0);
        let moving = [smithay::utils::Rectangle::new(
            (0, 0).into(),
            (w, h / 2).into(),
        )];
        let mut stripes = Vec::new();
        let mut bits = 0usize;
        for t in 0..300u16 {
            let mut frame = still.clone();
            let scrolled = crate::encoders::scrolled_text(W, H, t as usize + 1);
            frame[..W * H * 2].copy_from_slice(&scrolled[..W * H * 2]);
            let out = super::encode_cpu(
                &mut stripes,
                &frame,
                w,
                h,
                if t == 0 { &[] } else { &moving },
                &settings,
                t,
                false,
                false,
                t == 0,
            );
            if t >= 120 {
                bits += out.iter().map(|s| s.data.len() * 8).sum::<usize>();
            }
        }
        let kbps = bits as f64 * 60.0 / 180.0 / 1000.0;
        assert!(
            kbps <= 1.05 * f64::from(KBPS),
            "{kbps:.0} kbps under a {KBPS} kbps peak"
        );
    }

    /// A capped CRF session takes each new peak congestion control steers it to live: no key
    /// frame, and a scroll after a cut codes within the lower peak, where before it the rate
    /// factor's picture fit under the higher one.
    #[cfg(feature = "gpl")]
    #[test]
    fn x264_capped_crf_moves_its_peak_without_a_key_frame() {
        use crate::encoders::codec::{FRAME_KEY, h264_frame_type};
        const CUT: usize = 30;
        const LOW_KBPS: i32 = 1000;
        let vbv = |kbps: i32| {
            (crate::encoders::vbv_bits(
                kbps as u32 * 1000,
                60.0,
                0.0,
                crate::encoders::CAPPED_VBV_FRAMES,
            ) / 1000) as i32
        };
        let (u, v) = (vec![128u8; W * H / 4], vec![128u8; W * H / 4]);
        let mut enc = H264EncoderWrapper::new(
            W as i32,
            H as i32,
            25,
            false,
            60.0,
            4,
            false,
            100_000,
            vbv(100_000),
            0,
            0,
        )
        .expect("x264 init");
        let mut sizes = Vec::new();
        for i in 0..CUT + FRAMES {
            if i == CUT {
                enc.reconfigure_rate(LOW_KBPS, vbv(LOW_KBPS), 60.0);
            }
            let mut out = Vec::new();
            assert!(enc.encode_with_headers(
                &text_luma(i),
                &u,
                &v,
                W as i32,
                (W / 2) as i32,
                (W / 2) as i32,
                i as u16,
                i == 0,
                true,
                &mut out
            ));
            assert!(
                i == 0 || h264_frame_type(&out) != FRAME_KEY,
                "frame {i} is a key frame"
            );
            sizes.push(out.len() * 8);
        }
        let kbps = |frames: &[usize]| {
            frames.iter().sum::<usize>() as f64 * 60.0 / frames.len() as f64 / 1000.0
        };
        let (before, after) = (kbps(&sizes[1..CUT]), kbps(&sizes[CUT + 10..]));
        assert!(
            before > 2.0 * f64::from(LOW_KBPS),
            "the scroll ran at {before:.0} kbps under the high peak"
        );
        assert!(
            after <= 1.1 * f64::from(LOW_KBPS),
            "the scroll ran at {after:.0} kbps under a {LOW_KBPS} kbps peak"
        );
    }

    /// A CRF session capped or uncapped live codes its next key frame by the new setting.
    #[cfg(feature = "gpl")]
    #[test]
    fn x264_crf_takes_a_cap_set_or_lifted_live() {
        const VBV_KBIT: i32 = 1500;
        let (u, v) = (vec![128u8; W * H / 4], vec![128u8; W * H / 4]);
        let mut enc =
            H264EncoderWrapper::new(W as i32, H as i32, 12, false, 60.0, 4, false, 8000, 0, 0, 0)
                .expect("x264 init");
        let key = |enc: &mut H264EncoderWrapper| {
            let mut out = Vec::new();
            assert!(enc.encode_with_headers(
                &text_luma(0),
                &u,
                &v,
                W as i32,
                (W / 2) as i32,
                (W / 2) as i32,
                0,
                true,
                true,
                &mut out
            ));
            out.len() * 8
        };
        let uncapped = key(&mut enc);
        enc.reconfigure_rate(8000, VBV_KBIT, 60.0);
        let capped = key(&mut enc);
        enc.reconfigure_rate(8000, 0, 60.0);
        let lifted = key(&mut enc);
        assert!(
            capped <= VBV_KBIT as usize * 1000,
            "a {capped}-bit key frame after capping overflows the {VBV_KBIT} kbit buffer ({uncapped} bits before)"
        );
        assert!(
            lifted > 2 * capped,
            "the key frame after lifting the cap ({lifted} bits) is still capped"
        );
    }

    /// A frame a client lost is left out of the predictions: the next frame predicts from the
    /// newest frame before it and names it, a decoder that never saw the lost frames decodes it
    /// as one that saw everything does, and a loss the window no longer covers becomes a key
    /// frame. The stream declares the decoded picture buffer this needs.
    #[cfg(feature = "gpl")]
    #[test]
    fn x264_predicts_past_a_lost_frame() {
        use crate::encoders::codec::{FRAME_DELTA, FRAME_KEY, h264_frame_type};
        use crate::encoders::reference::{REFERENCE_FRAMES, Reference};
        use crate::encoders::sps::h264_max_num_ref_frames;
        use crate::webcam::decode::{Decoder as _, VideoDecoder};
        let (u, v) = (vec![128u8; W * H / 4], vec![128u8; W * H / 4]);
        let mut enc =
            H264EncoderWrapper::new(W as i32, H as i32, 20, false, 60.0, 4, false, 0, 0, 0, 0)
                .expect("x264 init");
        let encode = |enc: &mut H264EncoderWrapper, i: usize| {
            let y = text_luma(i);
            let mut out = Vec::new();
            assert!(enc.encode_with_headers(
                &y,
                &u,
                &v,
                W as i32,
                (W / 2) as i32,
                (W / 2) as i32,
                i as u16,
                i == 0,
                true,
                &mut out
            ));
            (out, enc.last_reference())
        };
        let mut frames: Vec<Vec<u8>> = Vec::new();
        for i in 0..8 {
            let (out, reference) = encode(&mut enc, i);
            assert_eq!(
                reference,
                if i == 0 {
                    Reference::None
                } else {
                    Reference::Frame(i as u16 - 1)
                }
            );
            frames.push(out);
        }
        assert_eq!(
            h264_max_num_ref_frames(&frames[0]),
            Some(REFERENCE_FRAMES),
            "the SPS declares the DPB"
        );
        // Frame 5 is reported lost once 6 and 7 have gone out.
        assert!(enc.invalidate_reference(5));
        let (out, reference) = encode(&mut enc, 8);
        assert_eq!(reference, Reference::Frame(4));
        assert_eq!(h264_frame_type(&out), FRAME_DELTA);
        frames.push(out);
        let (out, reference) = encode(&mut enc, 9);
        assert_eq!(reference, Reference::Frame(8));
        frames.push(out);
        let (mut whole, mut lossy) = (
            VideoDecoder::new(Codec::H264).unwrap(),
            VideoDecoder::new(Codec::H264).unwrap(),
        );
        for (i, f) in frames.iter().enumerate() {
            assert!(whole.decode(f).expect("decode"), "frame {i}");
            if !(5..8).contains(&i) {
                assert!(lossy.decode(f).expect("decode without 5-7"), "frame {i}");
            }
        }
        let apart = luma_distance(&whole.frame().unwrap(), &lossy.frame().unwrap());
        assert!(
            apart < 0.5,
            "the decoder that lost frames 5-7 shows frame 9 {apart:.2} off the one that saw them"
        );
        let source = text_luma(9);
        let off = lossy
            .frame()
            .unwrap()
            .y
            .chunks(lossy.frame().unwrap().y_stride)
            .take(H)
            .zip(source.chunks(W))
            .flat_map(|(row, src)| {
                row[..W]
                    .iter()
                    .zip(src)
                    .map(|(&a, &b)| (f64::from(a) - f64::from(b)).abs())
            })
            .sum::<f64>()
            / (W * H) as f64;
        assert!(
            off < 6.0,
            "frame 9 decoded without frames 5-7 is {off:.2} off the picture painted"
        );
        for i in 10..20 {
            frames.push(encode(&mut enc, i).0);
        }
        // Frame 9 has left an 8-frame window holding 12..19, so every reference predicts
        // through it: the next frame is a key frame.
        assert!(enc.invalidate_reference(9));
        let (out, reference) = encode(&mut enc, 20);
        assert_eq!(reference, Reference::None);
        assert_eq!(h264_frame_type(&out), FRAME_KEY);
    }

    /// x264's buffer is the one its level holds: a 3840x2160 picture at 60 fps fills level 5.2,
    /// whose buffer holds five frames, a 3840x1600 one seven, a 2560x1600 one every reference;
    /// the cap at one reference holds it to one. The CPU path reads it off the settings as the
    /// session opens it, and a session opened at 3840x2160 declares the five.
    #[cfg(feature = "gpl")]
    #[test]
    fn x264_opens_the_buffer_its_level_holds() {
        use super::{h264_session_references, x264_dpb_frames};
        use crate::CaptureSettings;
        use crate::encoders::reference::REFERENCE_FRAMES;
        use crate::encoders::sps::h264_max_num_ref_frames;
        assert_eq!(x264_dpb_frames(3840, 2160, 60, 0, 0), 5);
        assert_eq!(x264_dpb_frames(3840, 1600, 60, 0, 0), 7);
        assert_eq!(x264_dpb_frames(2560, 1600, 60, 0, 0), REFERENCE_FRAMES);
        assert_eq!(x264_dpb_frames(3840, 2160, 60, 0, 1), 1);
        let mut settings = CaptureSettings {
            width: 3840,
            height: 2160,
            target_fps: 60.0,
            video_reference_frames: 0,
            ..Default::default()
        };
        assert_eq!(h264_session_references(&settings), 5);
        settings.video_reference_frames = 1;
        assert_eq!(h264_session_references(&settings), 1);
        let (w, h) = (3840usize, 2160usize);
        let (y, u, v) = (
            vec![16u8; w * h],
            vec![128u8; w * h / 4],
            vec![128u8; w * h / 4],
        );
        let mut enc =
            H264EncoderWrapper::new(w as i32, h as i32, 20, false, 60.0, 4, false, 0, 0, 0, 0)
                .expect("x264 init");
        let mut out = Vec::new();
        assert!(enc.encode_with_headers(
            &y,
            &u,
            &v,
            w as i32,
            (w / 2) as i32,
            (w / 2) as i32,
            0,
            true,
            true,
            &mut out
        ));
        assert_eq!(h264_max_num_ref_frames(&out), Some(5));
    }

    /// A session told to keep one reference frame (`video_reference_frames`) declares a decoded
    /// picture buffer of one, and a loss of the frame before the last is a key frame.
    #[cfg(feature = "gpl")]
    #[test]
    fn x264_keeps_the_reference_frames_it_is_given() {
        use crate::encoders::codec::{FRAME_KEY, h264_frame_type};
        use crate::encoders::sps::h264_max_num_ref_frames;
        let (u, v) = (vec![128u8; W * H / 4], vec![128u8; W * H / 4]);
        let report = crate::report::StreamReport::new("x11");
        let _scope = crate::report::enter(&report);
        let mut enc = H264EncoderWrapper::with_depth(
            W as i32, H as i32, 20, false, 8, 60.0, 1, false, 0, 0, 0, 0, 1,
        )
        .expect("x264 init");
        let mut frames = Vec::new();
        for i in 0..4usize {
            let mut out = Vec::new();
            assert!(enc.encode_with_headers(
                &text_luma(i),
                &u,
                &v,
                W as i32,
                (W / 2) as i32,
                (W / 2) as i32,
                i as u16,
                i == 0,
                true,
                &mut out
            ));
            frames.push(out);
        }
        assert_eq!(h264_max_num_ref_frames(&frames[0]), Some(1));
        assert!(enc.invalidate_reference(3));
        let mut out = Vec::new();
        assert!(enc.encode_with_headers(
            &text_luma(4),
            &u,
            &v,
            W as i32,
            (W / 2) as i32,
            (W / 2) as i32,
            4,
            false,
            true,
            &mut out
        ));
        assert_eq!(h264_frame_type(&out), FRAME_KEY, "nothing older is held");
        let mut out = Vec::new();
        assert!(enc.encode_with_headers(
            &text_luma(5),
            &u,
            &v,
            W as i32,
            (W / 2) as i32,
            (W / 2) as i32,
            5,
            true,
            true,
            &mut out
        ));
        assert_eq!(h264_frame_type(&out), FRAME_KEY);
        let totals = report.totals();
        assert_eq!(
            totals.key_frames,
            crate::report::KeyFrameCounts {
                reconfigure: 1,
                loss_out_of_window: 1,
                requested: 1,
                ..Default::default()
            },
            "the first frame starts the window, the loss of the one frame held costs the next, \
             and a forced one is the caller's"
        );
        assert_eq!(
            totals.invalidations,
            crate::report::InvalidationCounts {
                key_frame: 1,
                ..Default::default()
            }
        );
    }

    /// A reference depth changed live (`LiveTunables::video_reference_frames`) reopens the
    /// x264 session at it on a key frame, and an unchanged one codes on.
    #[cfg(feature = "gpl")]
    #[test]
    fn x264_reopens_at_a_changed_reference_depth() {
        use crate::encoders::codec::{FRAME_DELTA, FRAME_KEY, h264_frame_type};
        use crate::encoders::sps::h264_max_num_ref_frames;
        let mut settings = CaptureSettings {
            width: W as i32,
            height: H as i32,
            codec: Codec::H264,
            target_fps: 60.0,
            video_streaming_mode: true,
            omit_stripe_headers: true,
            video_reference_frames: 1,
            ..Default::default()
        };
        let mut stripes = Vec::new();
        let mut encode = |settings: &CaptureSettings, i: usize| {
            let argb: Vec<u8> = text_luma(i).iter().flat_map(|&l| [l, l, l, 255]).collect();
            let out = super::encode_cpu(
                &mut stripes,
                &argb,
                W as i32,
                H as i32,
                &[],
                settings,
                i as u16,
                false,
                true,
                i == 0,
            );
            assert_eq!(out.len(), 1, "frame {i} is one full-frame stripe");
            out[0].data.to_vec()
        };
        let first = encode(&settings, 0);
        assert_eq!(h264_max_num_ref_frames(&first), Some(1));
        assert_eq!(h264_frame_type(&encode(&settings, 1)), FRAME_DELTA);
        settings.video_reference_frames = 0;
        let reopened = encode(&settings, 2);
        assert_eq!(
            h264_frame_type(&reopened),
            FRAME_KEY,
            "the reopen codes a key frame"
        );
        assert!(
            h264_max_num_ref_frames(&reopened).is_some_and(|n| n > 1),
            "at the session's own depth"
        );
        assert_eq!(
            h264_frame_type(&encode(&settings, 3)),
            FRAME_DELTA,
            "and codes on"
        );
        // Given back, the depth waits for the picture to move; taken again before it did, it
        // codes the key frame a reopen would have.
        settings.video_reference_frames = 1;
        assert_eq!(h264_frame_type(&encode(&settings, 3)), FRAME_DELTA);
        assert_eq!(h264_frame_type(&encode(&settings, 3)), FRAME_DELTA);
        settings.video_reference_frames = 0;
        assert_eq!(h264_frame_type(&encode(&settings, 3)), FRAME_KEY);
        settings.video_reference_frames = 1;
        let moving: Vec<_> = (4..90).map(|i| encode(&settings, i)).collect();
        let keys: Vec<_> = moving
            .iter()
            .filter(|f| h264_frame_type(f) == FRAME_KEY)
            .collect();
        assert_eq!(
            keys.len(),
            1,
            "a picture that moves takes it on one key frame"
        );
        assert_eq!(h264_max_num_ref_frames(keys[0]), Some(1));
    }

    /// x264 counts `frame_num` in sixteen values and the stream in 4096 (`WideFrameNum`): a loss
    /// covering frame 16, where x264's own count wraps, is predicted past, and one covering frame
    /// 4096 is answered with a key frame, since past a gap across the stream's wrap FFmpeg's
    /// decoder drops about a range of pictures.
    #[test]
    #[cfg(feature = "gpl")]
    fn x264_answers_a_loss_at_the_frame_num_wrap_with_a_key_frame() {
        use crate::encoders::codec::{FRAME_DELTA, FRAME_KEY, h264_frame_type};
        use crate::encoders::reference::Reference;
        use crate::encoders::sps::h264_frame_num_range;
        use crate::webcam::decode::{Decoder as _, VideoDecoder};
        let (w, h) = (160usize, 96usize);
        let (u, v) = (vec![128u8; w * h / 4], vec![128u8; w * h / 4]);
        let mut enc =
            H264EncoderWrapper::new(w as i32, h as i32, 20, false, 60.0, 1, false, 0, 0, 0, 0)
                .expect("x264 init");
        let encode = |enc: &mut H264EncoderWrapper, i: usize| {
            let y: Vec<u8> = (0..w * h)
                .map(|p| ((p % w + p / w + 3 * i) * 5 % 256) as u8)
                .collect();
            let mut out = Vec::new();
            assert!(enc.encode_with_headers(
                &y,
                &u,
                &v,
                w as i32,
                (w / 2) as i32,
                (w / 2) as i32,
                i as u16,
                i == 0,
                true,
                &mut out
            ));
            (out, enc.last_reference())
        };
        let (mut whole, mut lossy) = (
            VideoDecoder::new(Codec::H264).unwrap(),
            VideoDecoder::new(Codec::H264).unwrap(),
        );
        let (first, _) = encode(&mut enc, 0);
        let range = h264_frame_num_range(&first).expect("the key frame carries the SPS") as usize;
        assert_eq!(range, 4096, "x264's sixteen values, a byte wider");
        assert!(whole.decode(&first).expect("decode") && lossy.decode(&first).expect("decode"));
        for i in 1..=18 {
            let (out, _) = encode(&mut enc, i);
            assert!(whole.decode(&out).expect("decode"), "frame {i}");
            if i < 16 {
                assert!(lossy.decode(&out).expect("decode"), "frame {i}");
            }
        }
        assert!(enc.invalidate_reference(16), "x264's wrap frame is lost");
        let (out, reference) = encode(&mut enc, 19);
        assert_eq!(reference, Reference::Frame(15));
        assert_eq!(h264_frame_type(&out), FRAME_DELTA);
        assert!(whole.decode(&out).expect("decode"));
        assert!(lossy.decode(&out).expect("decode past x264's wrap"));
        let apart = luma_distance(&whole.frame().unwrap(), &lossy.frame().unwrap());
        assert!(
            apart < 0.5,
            "the decoder that lost frames 16-18 shows frame 19 {apart:.2} off the one that saw them"
        );
        for i in 20..=range {
            let (out, _) = encode(&mut enc, i);
            if i < range {
                assert!(lossy.decode(&out).expect("decode"), "frame {i}");
            }
        }
        assert!(
            enc.invalidate_reference(range as u16),
            "the stream's wrap frame is reported lost"
        );
        let (out, reference) = encode(&mut enc, range + 1);
        assert_eq!(reference, Reference::None);
        assert_eq!(h264_frame_type(&out), FRAME_KEY);
        assert!(
            lossy.decode(&out).expect("decode past the wrap"),
            "the decoder that never saw the wrap frame shows the next one"
        );
        assert_eq!(
            encode(&mut enc, range + 2).1,
            Reference::Frame(range as u16 + 1)
        );
        assert!(
            enc.invalidate_reference(range as u16 + 2),
            "the count restarted at the key frame"
        );
        assert_eq!(
            encode(&mut enc, range + 3).1,
            Reference::Frame(range as u16 + 1)
        );
    }

    /// A frame predicting past ones a client was not sent decodes in OpenH264's decoder without
    /// error concealment, which refuses a gap in `frame_num` the sequence parameter set does not
    /// allow, and shows what a decoder that saw every frame does.
    #[test]
    #[cfg(feature = "gpl")]
    fn a_strict_decoder_takes_the_frame_after_a_gap() {
        use crate::encoders::reference::Reference;
        use openh264::decoder::Decoder;
        use openh264::formats::YUVSource as _;
        let (w, h) = (320usize, 192usize);
        let (u, v) = (vec![128u8; w * h / 4], vec![128u8; w * h / 4]);
        let mut enc =
            H264EncoderWrapper::new(w as i32, h as i32, 20, false, 60.0, 1, false, 0, 0, 0, 0)
                .expect("x264 init");
        let (mut whole, mut lossy) = (Decoder::new().unwrap(), Decoder::new().unwrap());
        for i in 0..24usize {
            if i == 8 || i == 18 {
                assert!(enc.invalidate_reference(i as u16 - 3), "ahead of {i}");
            }
            let y: Vec<u8> = (0..w * h)
                .map(|p| ((p % w + p / w + 3 * i) * 5 % 256) as u8)
                .collect();
            let mut out = Vec::new();
            let (cw, first) = ((w / 2) as i32, i == 0);
            assert!(enc.encode_with_headers(
                &y, &u, &v, w as i32, cw, cw, i as u16, first, true, &mut out
            ));
            let full = whole.decode(&out).expect("decode").expect("a picture");
            // Frames 5 to 7 and 15 to 17, the second run across x264's own wrap, are not sent.
            if (5..8).contains(&i) || (15..18).contains(&i) {
                continue;
            }
            if i == 8 || i == 18 {
                assert_eq!(enc.last_reference(), Reference::Frame(i as u16 - 4));
            }
            let part = lossy
                .decode(&out)
                .unwrap_or_else(|e| panic!("frame {i}: {e}"))
                .unwrap_or_else(|| panic!("frame {i}: no picture"));
            assert!(part.y() == full.y(), "frame {i} shows another picture");
        }
    }

    /// Mean absolute luma difference between two decoded pictures.
    #[cfg(feature = "gpl")]
    fn luma_distance(
        a: &crate::webcam::convert::I420View<'_>,
        b: &crate::webcam::convert::I420View<'_>,
    ) -> f64 {
        let rows =
            a.y.chunks(a.y_stride)
                .zip(b.y.chunks(b.y_stride))
                .take(a.height);
        rows.flat_map(|(ra, rb)| {
            ra[..a.width]
                .iter()
                .zip(&rb[..a.width])
                .map(|(&x, &y)| (f64::from(x) - f64::from(y)).abs())
        })
        .sum::<f64>()
            / (a.width * a.height) as f64
    }

    /// Encode the same scrolling-text sequence through the OpenH264 full-frame encoder (luma
    /// broadcast to a gray BGRA frame), returning each frame's bitstream for comparison with the
    /// x264 run.
    fn encode_oh264(cbr: bool, kbps: i32, crf: i32, min_qp: i32, max_qp: i32) -> Vec<Vec<u8>> {
        let s = CaptureSettings {
            width: W as i32,
            height: H as i32,
            target_fps: 60.0,
            codec: Codec::H264,
            video_cbr_mode: cbr,
            video_bitrate_kbps: kbps,
            video_crf: crf,
            video_min_qp: min_qp,
            video_max_qp: max_qp,
            ..Default::default()
        };
        let mut enc = Openh264Encoder::new(&s).expect("oh264 init");
        (0..FRAMES)
            .map(|i| {
                let y = text_luma(i);
                let mut bgra = vec![255u8; W * H * 4];
                for (px, &l) in bgra.as_chunks_mut::<4>().0.iter_mut().zip(y.iter()) {
                    px[0] = l;
                    px[1] = l;
                    px[2] = l;
                }
                enc.encode_host_argb(&bgra, W * 4, i as u64, i == 0, false)
                    .expect("oh264 encode")
            })
            .collect()
    }

    /// Decode a sequence of H.264 frames back to tightly-packed luma planes (dropping empty
    /// frames and the decoded chroma) for PSNR comparison.
    fn decode_luma(frames: &[Vec<u8>]) -> Vec<Vec<u8>> {
        let mut dec = Decoder::new().expect("decoder");
        let mut out = Vec::new();
        for f in frames {
            if f.is_empty() {
                continue;
            }
            if let Ok(Some(img)) = dec.decode(f) {
                let (w, h) = img.dimensions();
                let stride = img.strides().0;
                let mut y = vec![0u8; w * h];
                for r in 0..h {
                    y[r * w..r * w + w].copy_from_slice(&img.y()[r * stride..r * stride + w]);
                }
                out.push(y);
            }
        }
        out
    }

    /// Mean per-frame luma PSNR (dB) between two decoded sequences, treating a zero-MSE frame
    /// as 99 dB.
    fn mean_psnr(a: &[Vec<u8>], b: &[Vec<u8>]) -> f64 {
        let n = a.len().min(b.len());
        let mut acc = 0.0;
        for i in 0..n {
            let mse: f64 = a[i]
                .iter()
                .zip(b[i].iter())
                .map(|(&x, &y)| {
                    let d = f64::from(x) - f64::from(y);
                    d * d
                })
                .sum::<f64>()
                / a[i].len() as f64;
            acc += if mse <= 0.0 {
                99.0
            } else {
                10.0 * (255.0f64 * 255.0 / mse).log10()
            };
        }
        acc / n.max(1) as f64
    }

    /// Average encoded bitrate (kbps) of a frame sequence, assuming 60 fps playback.
    fn kbps(frames: &[Vec<u8>]) -> f64 {
        frames.iter().map(|f| f.len()).sum::<usize>() as f64 * 8.0 * 60.0 / FRAMES as f64 / 1000.0
    }

    /// Diagnostic that the CBR QP clamp is actually plumbed through to x264, printing a
    /// bitrate/PSNR table on scrolling text and asserting the effect.
    ///
    /// Encodes worst-case scrolling text at 2 Mbps CBR across a sweep of `max_qp` values (plus a
    /// separate `min_qp` sweep on an over-provisioned 12 Mbps budget), measuring luma PSNR against a
    /// near-lossless CRF-12 reference from the same encoder so color-conversion differences cancel
    /// out. Capping `max_qp` at 30 on rate-starved content must lift fidelity by more than 0.5 dB
    /// over the unclamped run — proving the clamp reaches the encoder rather than being silently
    /// dropped (paid for in bitrate overshoot).
    #[cfg(feature = "gpl")]
    #[test]
    fn cbr_qp_bound_sweep_x264() {
        let reference = decode_luma(&encode_x264(false, 0, 12, 0, 0));

        println!("scrolling-text 720p60 @ 2 Mbps CBR, x264 (PSNR vs own CRF-12 decode):");
        let mut rows = Vec::new();
        for &max_qp in &[0i32, 45, 40, 35, 30] {
            let x = encode_x264(true, 2000, 25, 0, max_qp);
            let psnr = mean_psnr(&decode_luma(&x), &reference);
            println!(
                "  max_qp {:>2}: {:>8.1} kbps / {:>5.2} dB",
                max_qp,
                kbps(&x),
                psnr
            );
            rows.push((max_qp, psnr));
        }
        println!("scrolling-text 720p60 @ 12 Mbps CBR, x264 min-QP sweep:");
        for &min_qp in &[0i32, 10, 15] {
            let x = encode_x264(true, 12000, 25, min_qp, 0);
            let psnr = mean_psnr(&decode_luma(&x), &reference);
            println!(
                "  min_qp {:>2}: {:>8.1} kbps / {:>5.2} dB",
                min_qp,
                kbps(&x),
                psnr
            );
        }

        let base = rows[0].1;
        let capped = rows.last().unwrap().1;
        assert!(
            capped > base + 0.5,
            "x264 max-QP clamp had no effect: {capped:.2} vs {base:.2} dB"
        );
    }

    /// The OpenH264 counterpart of [`cbr_qp_bound_sweep_x264`]: the software H.264 sweep of a
    /// build without the `gpl` feature, where OpenH264 is the encoder behind every stripe.
    ///
    /// Same scrolling-text workload and 2 Mbps CBR `max_qp` sweep, with luma PSNR measured against
    /// this encoder's own near-lossless QP-12 reference. Capping `max_qp` at 30 must lift fidelity
    /// by more than 0.5 dB over the unclamped run.
    #[test]
    fn cbr_qp_bound_sweep_openh264() {
        let reference = decode_luma(&encode_oh264(false, 0, 12, 0, 0));

        println!("scrolling-text 720p60 @ 2 Mbps CBR, oh264 (PSNR vs own QP-12 decode):");
        let mut rows = Vec::new();
        for &max_qp in &[0i32, 45, 40, 35, 30] {
            let o = encode_oh264(true, 2000, 25, 0, max_qp);
            let psnr = mean_psnr(&decode_luma(&o), &reference);
            println!(
                "  max_qp {:>2}: {:>8.1} kbps / {:>5.2} dB",
                max_qp,
                kbps(&o),
                psnr
            );
            rows.push((max_qp, psnr));
        }

        let base = rows[0].1;
        let capped = rows.last().unwrap().1;
        assert!(
            capped > base + 0.5,
            "oh264 max-QP clamp had no effect: {capped:.2} vs {base:.2} dB"
        );
    }

    /// A capture rate shed to a few frames a second and climbing back, as congestion control
    /// steers it, costs a constant-rate session no key frame: x264 is told the rate that leaves
    /// each frame its budget at the frame rate it is coded at.
    #[cfg(feature = "gpl")]
    #[test]
    fn x264_takes_a_frame_rate_shed_and_climbing_back_without_a_key_frame() {
        use crate::encoders::codec::{FRAME_DELTA, FRAME_KEY, h264_frame_type};
        const KBPS: i32 = 4000;
        let vbv =
            |fps: f64| (crate::encoders::vbv_bits(KBPS as u32 * 1000, fps, 0.0, 0.0) / 1000) as i32;
        let mut enc = H264EncoderWrapper::new(
            W as i32,
            H as i32,
            25,
            false,
            60.0,
            1,
            true,
            KBPS,
            vbv(60.0),
            0,
            0,
        )
        .expect("x264 init");
        let (u, v) = (vec![128u8; W * H / 4], vec![128u8; W * H / 4]);
        let steps = [
            (60.0, 4000),
            (6.0, 40000),
            (7.5, 32000),
            (18.75, 12800),
            (45.0, 5333),
            (60.0, 4000),
        ];
        for (i, (fps, told)) in steps.into_iter().enumerate() {
            enc.reconfigure_rate(KBPS, vbv(fps), fps);
            let mut out = Vec::new();
            enc.encode_with_headers(
                &text_luma(i),
                &u,
                &v,
                W as i32,
                (W / 2) as i32,
                (W / 2) as i32,
                i as u16,
                i == 0,
                true,
                &mut out,
            );
            let kind = if i == 0 { FRAME_KEY } else { FRAME_DELTA };
            assert_eq!(h264_frame_type(&out), kind, "at {fps} fps");
            let rc = enc.params().rc;
            assert_eq!(
                (rc.i_bitrate, rc.i_vbv_max_bitrate, rc.i_vbv_buffer_size),
                (told, told, vbv(fps)),
                "at {fps} fps"
            );
        }
    }

    /// A frame rate past the level the stream declared reopens the session on a key frame at a
    /// higher one, which a decoder learns from no other frame; one the level admits is taken live
    /// though the session opened at a lower one. A constant-quality session reopens at either.
    /// So does a frame rate the level admits that comes with a bitrate it does not.
    #[cfg(feature = "gpl")]
    #[test]
    fn x264_reopens_for_a_frame_rate_past_its_level() {
        use crate::encoders::codec::{FRAME_DELTA, FRAME_KEY, h264_frame_type};
        let (u, v) = (vec![128u8; W * H / 4], vec![128u8; W * H / 4]);
        for (cbr, at_60) in [(true, FRAME_DELTA), (false, FRAME_KEY)] {
            let mut enc = H264EncoderWrapper::new(
                W as i32, H as i32, 25, false, 30.0, 1, cbr, 4000, 200, 0, 0,
            )
            .expect("x264 init");
            let mut coded = Vec::new();
            for (i, fps) in [30.0, 60.0, 240.0].into_iter().enumerate() {
                enc.reconfigure_rate(4000, 200, fps);
                let mut out = Vec::new();
                enc.encode_with_headers(
                    &text_luma(i),
                    &u,
                    &v,
                    W as i32,
                    (W / 2) as i32,
                    (W / 2) as i32,
                    i as u16,
                    i == 0,
                    true,
                    &mut out,
                );
                coded.push((h264_frame_type(&out), enc.params().i_level_idc));
            }
            let kinds: Vec<_> = coded.iter().map(|c| c.0).collect();
            assert_eq!(kinds, [FRAME_KEY, at_60, FRAME_KEY], "constant rate: {cbr}");
            assert_eq!(coded[1].1, coded[0].1, "30 and 60 fps share a level");
            assert!(coded[2].1 > coded[0].1, "240 fps: {coded:?}");
        }
        let (w, h) = (640usize, 360usize);
        let (y, uv) = (vec![90u8; w * h], vec![128u8; w * h / 4]);
        let mut enc =
            H264EncoderWrapper::new(w as i32, h as i32, 25, false, 8.0, 1, true, 1000, 200, 0, 0)
                .expect("x264 init");
        let mut coded = Vec::new();
        for (i, (fps, kbps)) in [(8.0, 1000), (20.0, 3000), (10.0, 8000)]
            .into_iter()
            .enumerate()
        {
            enc.reconfigure_rate(kbps, 200, fps);
            let mut out = Vec::new();
            enc.encode_with_headers(
                &y,
                &uv,
                &uv,
                w as i32,
                (w / 2) as i32,
                (w / 2) as i32,
                i as u16,
                i == 0,
                true,
                &mut out,
            );
            coded.push((h264_frame_type(&out), enc.params().i_level_idc));
        }
        let kinds: Vec<_> = coded.iter().map(|c| c.0).collect();
        assert_eq!(kinds, [FRAME_KEY, FRAME_DELTA, FRAME_KEY], "{coded:?}");
        assert!(coded[2].1 > coded[1].1, "8 Mbit/s: {coded:?}");
    }

    /// The session a held key frame opens at a shed frame rate keeps the decoded picture buffer
    /// of the one it replaces: 3840x2160 fills a shorter one at 30 fps than at 120, and the climb
    /// back within the declared level opens no session with the longer one again.
    #[cfg(feature = "gpl")]
    #[test]
    fn a_held_key_frame_at_a_shed_frame_rate_keeps_the_sessions_buffer() {
        use super::x264_dpb_frames;
        let mut enc =
            H264EncoderWrapper::new(3840, 2160, 25, false, 120.0, 1, true, 20000, 200, 0, 0)
                .expect("x264 init");
        let depth = |enc: &H264EncoderWrapper| enc.params().i_dpb_size as u32;
        let opened = x264_dpb_frames(3840, 2160, 120, 20_000_000, 0);
        assert!(x264_dpb_frames(3840, 2160, 30, 20_000_000, 0) < opened);
        assert_eq!(depth(&enc), opened);
        enc.reconfigure_rate(20000, 200, 30.0);
        enc.hold_quantizer(20);
        assert!(enc.open_for_held_key());
        assert_eq!(depth(&enc), opened);
        enc.restore_rate();
        enc.reconfigure_rate(20000, 200, 120.0);
        assert_eq!((depth(&enc), enc.current_fps.fps()), (opened, 120.0));
    }

    /// After a live frame-rate change the CBR stream still tracks the configured bitrate.
    ///
    /// x264's per-frame CBR budget is `bitrate / fps`, so halving the frame rate at a fixed kbps
    /// budget must roughly double each encoded frame while the per-second bitrate holds. This encodes
    /// incompressible full-frame noise at 20 Mbps CBR (content the rate controller cannot undershoot,
    /// so per-frame size sits at the budget; a budget the noise cannot meet within the quantizer
    /// ceiling would read the encoder's shortfall instead), measures the mean encoded frame size at 60 fps, drops
    /// to 30 fps through `reconfigure_rate`, and requires the per-frame size to roughly double — so
    /// the per-second bitrate holds, where a session left budgeting for 60 fps would halve it
    /// (`x264_encoder_reconfig` never applies a frame-rate change). Single-threaded so the rate-control measurement is deterministic; warmup frames are
    /// discarded so the ABR controller does not skew the mean.
    #[cfg(feature = "gpl")]
    #[test]
    fn cbr_bitrate_tracks_configured_rate_after_fps_change() {
        const TARGET_KBPS: i32 = 20000;
        const WARMUP: usize = 24;
        const MEASURED: usize = 96;
        let u = vec![128u8; (W / 2) * (H / 2)];
        let v = vec![128u8; (W / 2) * (H / 2)];
        let vbv = |fps: f64| {
            (crate::encoders::vbv_bits((TARGET_KBPS as u32) * 1000, fps, 0.0, 0.0) / 1000).max(1)
                as i32
        };
        // A fresh incompressible luma plane every frame, so inter-prediction cannot cheapen a
        // frame and CBR must spend its whole per-frame budget: the per-frame size then reads the
        // budget directly, which is exactly what a frame-rate change is supposed to move.
        let noise_luma = |frame: usize| -> Vec<u8> {
            let mut y = vec![0u8; W * H];
            let mut s = (frame as u32).wrapping_mul(2654435761).wrapping_add(1);
            for p in y.iter_mut() {
                s ^= s << 13;
                s ^= s >> 17;
                s ^= s << 5;
                *p = (s >> 24) as u8;
            }
            y
        };

        let mut enc = H264EncoderWrapper::new(
            W as i32,
            H as i32,
            25,
            false,
            60.0,
            1,
            true,
            TARGET_KBPS,
            vbv(60.0),
            0,
            0,
        )
        .expect("x264 init");

        let measure = |enc: &mut H264EncoderWrapper, start: usize| -> f64 {
            let mut bytes = 0usize;
            let mut counted = 0usize;
            for i in start..start + WARMUP + MEASURED {
                let y = noise_luma(i);
                let mut out = Vec::new();
                enc.encode_with_headers(
                    &y,
                    &u,
                    &v,
                    W as i32,
                    (W / 2) as i32,
                    (W / 2) as i32,
                    i as u16,
                    i == start,
                    true,
                    &mut out,
                );
                if i >= start + WARMUP && !out.is_empty() {
                    bytes += out.len();
                    counted += 1;
                }
            }
            bytes as f64 / counted.max(1) as f64
        };

        let per_frame_60 = measure(&mut enc, 0);
        enc.reconfigure_rate(TARGET_KBPS, vbv(30.0), 30.0);
        let per_frame_30 = measure(&mut enc, 1000);

        let eff_60 = per_frame_60 * 8.0 * 60.0 / 1000.0;
        let eff_30 = per_frame_30 * 8.0 * 30.0 / 1000.0;
        println!(
            "x264 CBR {TARGET_KBPS} kbps: 60fps {eff_60:.0} kbps ({per_frame_60:.0} B/frame), 30fps {eff_30:.0} kbps ({per_frame_30:.0} B/frame)"
        );

        let ratio = per_frame_30 / per_frame_60.max(1.0);
        assert!(
            (1.5..2.6).contains(&ratio),
            "30fps per-frame size {per_frame_30:.0} B vs 60fps {per_frame_60:.0} B (ratio {ratio:.2}); halving fps should roughly double each frame"
        );
        assert!(
            eff_30 > eff_60 * 0.75,
            "30fps effective bitrate {eff_30:.0} kbps collapsed from the 60fps {eff_60:.0} kbps; fps change did not re-budget the bitrate"
        );
    }
}
