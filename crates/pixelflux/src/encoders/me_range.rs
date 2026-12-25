/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Per-frame UMH motion-search range adaptation for software x264.
//!
//! Compares a `1/8`-scale smoothed luma thumbnail against the previous frame before
//! `x264_encoder_encode`. Frames whose changed regions are explained within `±16 px` of zero
//! motion or the prior dominant translation narrow `i_me_range` to `24`; frames with unexplained
//! large motion widen to `64` immediately, and partial-screen turning or accelerating drags hold
//! wide for [`WIDE_HOLD_FRAMES`] frames while steady scrolls remain free to narrow on the next
//! frame.

use std::cell::Cell;

/// Default wide UMH search range in pixels. A fast 96 px/frame window drag that turns takes
/// 1.4–2.8× the bytes at 32 px and 2.4–4.6× at 24 px for the same PSNR.
pub(crate) const X264_ME_RANGE: i32 = 64;

/// Narrow UMH search range used when changed regions match within x264's local/predicted window.
pub(crate) const X264_ADAPTIVE_ME_NARROW: i32 = 24;

/// Frames to remain at `base_range` without running motion search after a partial-screen
/// turning or accelerating wide classification. The last held frame refreshes the full thumbnail
/// and clears `prev_motion` so the following frame classifies cleanly.
const WIDE_HOLD_FRAMES: u8 = 6;

const MAX_PATCHES: usize = 24;
const MAX_COMPS: usize = 8;
const MIN_GRAD: u32 = 32;

thread_local! {
    static ME_RANGE: Cell<i32> = const { Cell::new(X264_ME_RANGE) };
    static ADAPTIVE_ME_NARROW: Cell<i32> = const { Cell::new(X264_ADAPTIVE_ME_NARROW) };
    #[cfg(test)]
    static ADAPTIVE_ME_STATS: Cell<(u64, u64)> = const { Cell::new((0, 0)) };
}

pub(crate) fn x264_me_range() -> i32 {
    ME_RANGE.get()
}

pub(crate) fn x264_adaptive_me_narrow() -> i32 {
    ADAPTIVE_ME_NARROW.get()
}

#[cfg(test)]
pub(crate) fn reset_adaptive_me_stats() {
    ADAPTIVE_ME_STATS.set((0, 0));
}

#[cfg(test)]
pub(crate) fn take_adaptive_me_stats() -> (u64, u64) {
    ADAPTIVE_ME_STATS.replace((0, 0))
}

/// Open x264 sessions on this thread with a fixed `range` in place of `X264_ME_RANGE` (disabling
/// adaptive range switching for fixed-range benchmarks and tests).
#[doc(hidden)]
pub fn set_x264_me_range(range: i32) {
    ME_RANGE.set(range);
    ADAPTIVE_ME_NARROW.set(0);
}

/// Set the narrow UMH search range for adaptive switching on this thread (`0` disables adaptive
/// switching; positive values below `ME_RANGE` enable it).
#[doc(hidden)]
pub fn set_x264_adaptive_me_narrow(range: i32) {
    ADAPTIVE_ME_NARROW.set(range);
}

/// Per-frame luma view passed to [`AdaptiveMeRange::classify`] before `x264_encoder_encode`.
pub(crate) struct LumaFrame<'a> {
    pub(crate) y_plane: &'a [u8],
    pub(crate) stride: usize,
    pub(crate) bit_depth: u32,
    pub(crate) mb_info: &'a [u8],
    pub(crate) is_idr: bool,
}

/// Same-frame motion-innovation classifier on a `1/8`-scale luma thumbnail.
pub(crate) struct AdaptiveMeRange {
    width: usize,
    height: usize,
    tw: usize,
    th: usize,
    base_range: i32,
    narrow_range: i32,
    raw_thumb: Vec<u8>,
    prev_thumb: Vec<u8>,
    curr_thumb: Vec<u8>,
    /// Coarse `64×64`-pixel (`8×8` thumbnail-cell) dirty map for multi-region sampling.
    coarse_w: usize,
    coarse_h: usize,
    coarse: Vec<u8>,
    comp_tiles: Vec<u16>,
    has_prev: bool,
    prev_motion: (i32, i32),
    wide_hold_left: u8,
}

impl AdaptiveMeRange {
    pub(crate) fn new(width: i32, height: i32, base_range: i32, narrow_range: i32) -> Self {
        let (width, height) = match (usize::try_from(width), usize::try_from(height)) {
            (Ok(w), Ok(h)) if w > 0 && h > 0 => (w, h),
            _ => (0, 0),
        };
        let tw = width / 8;
        let th = height / 8;
        let len = tw.saturating_mul(th);
        let coarse_w = tw.div_ceil(8);
        let coarse_h = th.div_ceil(8);
        let coarse_len = coarse_w.saturating_mul(coarse_h);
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
            coarse_w,
            coarse_h,
            coarse: vec![0; coarse_len],
            comp_tiles: Vec::with_capacity(coarse_len),
            has_prev: false,
            prev_motion: (0, 0),
            wide_hold_left: 0,
        }
    }

    /// Returns whether adaptive range switching is active for this session's geometry and ranges.
    pub(crate) fn is_enabled(&self) -> bool {
        self.narrow_range > 0
            && self.narrow_range < self.base_range
            && self.tw >= 12
            && self.th >= 12
    }

    /// Computes the `2×2`-box-smoothed thumbnail (`curr_thumb`) from `raw_thumb`.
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

    /// Rebuilds the entire `1/8`-scale luma thumbnail from `y_plane`.
    fn refresh_full_thumb(&mut self, y_plane: &[u8], stride: usize, bit_depth: u32) {
        let shift = bit_depth.saturating_sub(8);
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
        self.build_smooth_thumb();
    }

    /// Averages two rows of an 8-bit `8×8` luma block into one thumbnail sample.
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

    /// Averages two rows of a >8-bit little-endian `8×8` luma block into one 8-bit sample.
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

    /// Sums horizontal and vertical luma gradients across a `4×4` thumbnail patch.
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

    /// Computes the sum of absolute differences for a `4×4` thumbnail patch at displacement `(dx, dy)`.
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

    /// Returns whether any macroblock overlapping the `4×4` thumbnail patch is marked dirty.
    #[inline]
    fn patch_is_dirty(mb_info: &[u8], mb_w: usize, mb_h: usize, px: usize, py: usize) -> bool {
        let mbx0 = px / 2;
        let mbx1 = ((px + 3) / 2).min(mb_w - 1);
        let mby0 = py / 2;
        let mby1 = ((py + 3) / 2).min(mb_h - 1);
        for mby in mby0..=mby1 {
            let row = &mb_info[mby * mb_w..];
            if row[mbx0..=mbx1].contains(&0) {
                return true;
            }
        }
        false
    }

    /// Picks the highest-gradient dirty `4×4` patch inside `(x_lo, x_hi, y_lo, y_hi)`.
    fn best_patch_in_rect(
        &self,
        mb_info: &[u8],
        use_mb_info: bool,
        mb_dims: (usize, usize),
        rect: (usize, usize, usize, usize),
    ) -> (usize, usize, u32) {
        let (mb_w, mb_h) = mb_dims;
        let (x_lo, x_hi, y_lo, y_hi) = rect;
        let mut best = (0usize, 0usize, 0u32);
        if x_lo >= x_hi || y_lo >= y_hi {
            return best;
        }
        let step_y = ((y_hi - y_lo) / 3).max(1);
        let step_x = ((x_hi - x_lo) / 3).max(1);
        let mut py = y_lo;
        while py < y_hi {
            let mut px = x_lo;
            while px < x_hi {
                if !use_mb_info || Self::patch_is_dirty(mb_info, mb_w, mb_h, px, py) {
                    let g = Self::patch_grad(&self.curr_thumb, self.tw, px, py);
                    if g > best.2 {
                        best = (px, py, g);
                    }
                }
                px += step_x;
            }
            py += step_y;
        }
        best
    }

    /// Spreads up to [`MAX_PATCHES`] patches over the actual dirty coarse tiles, giving each
    /// connected dirty region a fair share so a small fast-dragged window beside a larger video
    /// still gets multiple patches.
    fn select_patches_from_dirty_tiles(
        &mut self,
        mb_info: &[u8],
        mb_w: usize,
        mb_h: usize,
        patches: &mut [(usize, usize, u32); MAX_PATCHES],
    ) -> (usize, usize) {
        let cw = self.coarse_w;
        let ch = self.coarse_h;
        let lim_x = self.tw.saturating_sub(5);
        let lim_y = self.th.saturating_sub(5);
        self.comp_tiles.clear();

        let mut comps: [(usize, usize); MAX_COMPS] = [(0, 0); MAX_COMPS];
        let mut n_comp = 0usize;
        for cy in 0..ch {
            for cx in 0..cw {
                let idx = cy * cw + cx;
                if self.coarse[idx] != 1 {
                    continue;
                }
                let start = self.comp_tiles.len();
                self.coarse[idx] = 2;
                self.comp_tiles.push(idx as u16);
                let mut head = start;
                while head < self.comp_tiles.len() {
                    let cur = usize::from(self.comp_tiles[head]);
                    head += 1;
                    let ux = cur % cw;
                    let uy = cur / cw;
                    if ux > 0 && self.coarse[cur - 1] == 1 {
                        self.coarse[cur - 1] = 2;
                        self.comp_tiles.push((cur - 1) as u16);
                    }
                    if ux + 1 < cw && self.coarse[cur + 1] == 1 {
                        self.coarse[cur + 1] = 2;
                        self.comp_tiles.push((cur + 1) as u16);
                    }
                    if uy > 0 && self.coarse[cur - cw] == 1 {
                        self.coarse[cur - cw] = 2;
                        self.comp_tiles.push((cur - cw) as u16);
                    }
                    if uy + 1 < ch && self.coarse[cur + cw] == 1 {
                        self.coarse[cur + cw] = 2;
                        self.comp_tiles.push((cur + cw) as u16);
                    }
                }
                let len = self.comp_tiles.len() - start;
                if n_comp < MAX_COMPS {
                    comps[n_comp] = (start, len);
                    n_comp += 1;
                } else if let Some((min_i, _)) =
                    comps.iter().enumerate().min_by_key(|(_, (_, l))| *l)
                    && len > comps[min_i].1
                {
                    comps[min_i] = (start, len);
                }
            }
        }
        if n_comp == 0 {
            return (0, 0);
        }

        let floor = (MAX_PATCHES / n_comp).clamp(1, 6);
        let mut quotas = [0usize; MAX_COMPS];
        let mut used = 0usize;
        for q in &mut quotas[..n_comp] {
            *q = floor;
            used += floor;
        }
        let rem = MAX_PATCHES.saturating_sub(used);
        let total_tiles: usize = comps[..n_comp].iter().map(|&(_, l)| l).sum();
        if rem > 0 && total_tiles > 0 {
            let mut left = rem;
            for i in 0..n_comp {
                let extra = (rem * comps[i].1 / total_tiles).min(left);
                quotas[i] += extra;
                left -= extra;
            }
            if left > 0 {
                quotas[0] += left;
            }
        }

        let mut n_patches = 0usize;
        for c in 0..n_comp {
            let (start, len) = comps[c];
            let quota = quotas[c].min(MAX_PATCHES - n_patches);
            if quota == 0 || len == 0 {
                continue;
            }
            if len >= quota {
                for s in 0..quota {
                    let tile = usize::from(self.comp_tiles[start + s * len / quota]);
                    let x0 = ((tile % cw) * 8).max(2);
                    let y0 = ((tile / cw) * 8).max(2);
                    let x1 = ((tile % cw) * 8 + 8).min(lim_x);
                    let y1 = ((tile / cw) * 8 + 8).min(lim_y);
                    let best =
                        self.best_patch_in_rect(mb_info, true, (mb_w, mb_h), (x0, x1, y0, y1));
                    if best.2 >= MIN_GRAD && n_patches < MAX_PATCHES {
                        patches[n_patches] = best;
                        n_patches += 1;
                    }
                }
            } else {
                let mut added = 0usize;
                'tiles: for qy in [0usize, 4] {
                    for qx in [0usize, 4] {
                        for k in 0..len {
                            let tile = usize::from(self.comp_tiles[start + k]);
                            let x0 = ((tile % cw) * 8 + qx).max(2);
                            let y0 = ((tile / cw) * 8 + qy).max(2);
                            let x1 = ((tile % cw) * 8 + qx + 4).min(lim_x);
                            let y1 = ((tile / cw) * 8 + qy + 4).min(lim_y);
                            let best = self.best_patch_in_rect(
                                mb_info,
                                true,
                                (mb_w, mb_h),
                                (x0, x1, y0, y1),
                            );
                            if best.2 >= MIN_GRAD && n_patches < MAX_PATCHES {
                                patches[n_patches] = best;
                                n_patches += 1;
                                added += 1;
                                if added >= quota || n_patches >= MAX_PATCHES {
                                    break 'tiles;
                                }
                            }
                        }
                    }
                }
            }
        }
        (n_patches, n_comp)
    }

    /// Classifies `frame` and returns the UMH `i_me_range` to configure on x264.
    pub(crate) fn classify(&mut self, frame: &LumaFrame<'_>) -> i32 {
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

    /// Runs the two-stage thumbnail motion classifier and updates hold and velocity state.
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
            self.wide_hold_left = 0;
            return base_range;
        }

        if is_idr || !self.has_prev {
            self.wide_hold_left = 0;
            self.refresh_full_thumb(y_plane, stride, bit_depth);
            self.has_prev = true;
            self.prev_motion = (0, 0);
            std::mem::swap(&mut self.prev_thumb, &mut self.curr_thumb);
            return base_range;
        }

        if self.wide_hold_left > 0 {
            self.wide_hold_left -= 1;
            if self.wide_hold_left == 0 {
                self.refresh_full_thumb(y_plane, stride, bit_depth);
                self.prev_motion = (0, 0);
                std::mem::swap(&mut self.prev_thumb, &mut self.curr_thumb);
            }
            return base_range;
        }

        let mb_w = self.width.div_ceil(16);
        let mb_h = self.height.div_ceil(16);
        let use_mb_info = mb_info.len() == mb_w * mb_h;
        let shift = bit_depth.saturating_sub(8);

        let mut dirty_mbs = 0usize;
        let mut min_tx = self.tw;
        let mut min_ty = self.th;
        let mut max_tx = 0usize;
        let mut max_ty = 0usize;

        if use_mb_info {
            if mb_info.iter().all(|&b| b != 0) {
                return narrow_range;
            }
            self.coarse.fill(0);
            let cw = self.coarse_w;
            let ch_max = self.coarse_h - 1;
            let cw_max = cw - 1;
            for mby in 0..mb_h {
                let ty0 = mby * 2;
                let ty1 = (ty0 + 2).min(self.th);
                let cy = (mby / 4).min(ch_max);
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
                    self.coarse[cy * cw + (mbx / 4).min(cw_max)] = 1;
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
            self.build_smooth_thumb();
        } else {
            dirty_mbs = mb_w * mb_h;
            min_tx = 0;
            min_ty = 0;
            max_tx = self.tw;
            max_ty = self.th;
            self.refresh_full_thumb(y_plane, stride, bit_depth);
        }

        if dirty_mbs == 0 {
            std::mem::swap(&mut self.prev_thumb, &mut self.curr_thumb);
            return narrow_range;
        }

        let partial_dirty = dirty_mbs * 4 < mb_w * mb_h * 3;
        let mut patches: [(usize, usize, u32); MAX_PATCHES] = [(0, 0, 0); MAX_PATCHES];
        let (n_patches, n_comp) = if use_mb_info && partial_dirty {
            self.select_patches_from_dirty_tiles(mb_info, mb_w, mb_h, &mut patches)
        } else {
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
            let mut n = 0usize;
            for cy in 0..gy {
                let y_lo = by0 + (by1 - by0) * cy / gy;
                let y_hi = (by0 + (by1 - by0) * (cy + 1) / gy).max(y_lo + 1).min(by1);
                for cx in 0..gx {
                    let x_lo = bx0 + (bx1 - bx0) * cx / gx;
                    let x_hi = (bx0 + (bx1 - bx0) * (cx + 1) / gx).max(x_lo + 1).min(bx1);
                    let best = self.best_patch_in_rect(
                        mb_info,
                        use_mb_info,
                        (mb_w, mb_h),
                        (x_lo, x_hi, y_lo, y_hi),
                    );
                    if best.2 >= MIN_GRAD && n < MAX_PATCHES {
                        patches[n] = best;
                        n += 1;
                    }
                }
            }
            (n, 1)
        };

        if n_patches < 3 {
            self.prev_motion = (0, 0);
            std::mem::swap(&mut self.prev_thumb, &mut self.curr_thumb);
            return base_range;
        }

        let (pdx, pdy) = self.prev_motion;
        let mut local_dx = [0i32; MAX_PATCHES];
        let mut local_dy = [0i32; MAX_PATCHES];
        let mut n_explained = 0usize;
        let mut suspect: [(usize, usize, u32); MAX_PATCHES] = [(0, 0, 0); MAX_PATCHES];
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

        if n_suspect == 0
            || (partial_dirty
                && n_comp == 1
                && (pdx != 0 || pdy != 0)
                && n_explained * 2 >= n_patches)
        {
            if n_explained > 0 {
                local_dx[..n_explained].sort_unstable();
                local_dy[..n_explained].sort_unstable();
                self.prev_motion = (local_dx[n_explained / 2], local_dy[n_explained / 2]);
            }
            std::mem::swap(&mut self.prev_thumb, &mut self.curr_thumb);
            return narrow_range;
        }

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
                if (partial_dirty && far_hits >= 3) || far_hits >= 5 {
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
            let prev_before = self.prev_motion;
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
                self.prev_motion = if agree * 2 >= far_hits {
                    (mdx, mdy)
                } else {
                    (0, 0)
                };
            } else {
                self.prev_motion = (0, 0);
            }
            if partial_dirty && !(prev_before == (0, 0) && self.prev_motion != (0, 0)) {
                self.wide_hold_left = WIDE_HOLD_FRAMES;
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CaptureSettings;
    use crate::encoders::Codec;
    use crate::fixtures::{Canvas, changed_blocks, paint_video};
    use crate::pipeline::X11Pipeline;
    use crate::webcam::decode::{Decoder as _, VideoDecoder};

    const EHFD_MOVES: &[(isize, isize)] = &[
        (0, 0),
        (92, 28),
        (-60, -88),
        (-96, 20),
        (30, 92),
        (94, -24),
        (-26, -94),
        (-34, 66),
        (92, 28),
        (-60, -88),
        (-96, 20),
        (30, 92),
        (94, -24),
    ];

    const FAST_124_MOVES: &[(isize, isize)] = &[
        (0, 0),
        (120, 40),
        (-120, -40),
        (-110, 60),
        (110, -60),
        (124, -30),
        (-124, 30),
        (120, -40),
        (-120, 40),
        (-110, -60),
        (110, 60),
        (124, 30),
        (-124, -30),
    ];

    fn rect_y_psnr(
        src_bgra: &[u8],
        dec_y: &[u8],
        dec_y_stride: usize,
        w: usize,
        rect: (usize, usize, usize, usize),
    ) -> f64 {
        let (x0, y0, rw, rh) = rect;
        let mut mse = 0.0f64;
        let mut count = 0usize;
        for y in y0..y0 + rh {
            for x in x0..x0 + rw {
                let i = (y * w + x) * 4;
                let b = f64::from(src_bgra[i]);
                let g = f64::from(src_bgra[i + 1]);
                let r = f64::from(src_bgra[i + 2]);
                let sy = 16.0 + (47.0 * r + 157.0 * g + 16.0 * b) / 256.0;
                let dy = f64::from(dec_y[y * dec_y_stride + x]);
                let diff = sy - dy;
                mse += diff * diff;
                count += 1;
            }
        }
        mse /= count as f64;
        if mse <= 1e-9 {
            99.0
        } else {
            10.0 * (255.0 * 255.0 / mse).log10()
        }
    }

    #[test]
    fn x264_adaptive_me_range_matches_wide_on_fast_drags() {
        let (w, h) = (1920usize, 1080usize);
        let mut desktop = vec![0u8; w * h * 4];
        paint_video(&mut desktop, w, (0, 0, w, h), 1);

        for (label, win_w, win_h, moves) in [
            ("large", 960usize, 648usize, EHFD_MOVES),
            ("medium", 480, 320, EHFD_MOVES),
            ("small", 192, 128, EHFD_MOVES),
            ("fast124", 960, 648, FAST_124_MOVES),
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

    /// Two simultaneous movements: a 192×128 window dragged fast (`EHFD_MOVES`) in one region
    /// beside a 640×360 video playing in another on a 1080p screen. Dirty-tile component sampling
    /// must catch the small dragged window immediately and match fixed 64 in both bytes and
    /// window-local Y-PSNR.
    #[test]
    fn x264_adaptive_me_range_widens_for_small_drag_beside_video() {
        let (w, h) = (1920usize, 1080usize);
        let (win_w, win_h) = (192usize, 128usize);
        let desktop = vec![48u8; w * h * 4];
        let window = Canvas::new(win_w, win_h);

        let run = |narrow: i32| -> (usize, f64, u64, u64) {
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
            let mut dec = VideoDecoder::new(Codec::H264).expect("decoder");
            let (mut frame, mut prev) = (desktop.clone(), vec![0u8; w * h * 4]);
            let (mut left, mut top) = (1300usize, 620usize);

            for t in 0..4 {
                frame.copy_from_slice(&desktop);
                paint_video(&mut frame, w, (32, 32, 640, 360), t);
                for (y, row) in window.bgra.chunks_exact(win_w * 4).enumerate() {
                    let at = ((top + y) * w + left) * 4;
                    frame[at..at + row.len()].copy_from_slice(row);
                }
                let changed = changed_blocks(&frame, &prev, w, h);
                prev.copy_from_slice(&frame);
                let stripes = pipeline.process_reported(&frame, w * 4, &changed);
                for s in &stripes {
                    assert!(dec.decode(&s.data).expect("decode warm"));
                }
            }
            reset_adaptive_me_stats();

            let mut bytes = 0usize;
            let mut psnr_sum = 0.0f64;
            let mut drag_frames = 0usize;
            for (step, &(dx, dy)) in EHFD_MOVES.iter().skip(1).enumerate() {
                left = left.checked_add_signed(dx).unwrap();
                top = top.checked_add_signed(dy).unwrap();
                frame.copy_from_slice(&desktop);
                paint_video(&mut frame, w, (32, 32, 640, 360), step + 4);
                for (y, row) in window.bgra.chunks_exact(win_w * 4).enumerate() {
                    let at = ((top + y) * w + left) * 4;
                    frame[at..at + row.len()].copy_from_slice(row);
                }
                let changed = changed_blocks(&frame, &prev, w, h);
                prev.copy_from_slice(&frame);
                let stripes = pipeline.process_reported(&frame, w * 4, &changed);
                let mut got_psnr = None;
                for s in &stripes {
                    bytes += s.data.len();
                    if dec.decode(&s.data).expect("decode drag")
                        && let Some(view) = dec.frame()
                    {
                        got_psnr = Some(rect_y_psnr(
                            &frame,
                            view.y,
                            view.y_stride,
                            w,
                            (left, top, win_w, win_h),
                        ));
                    }
                }
                psnr_sum += got_psnr.expect("decoder produced no frame");
                drag_frames += 1;
            }
            let (n, wi) = take_adaptive_me_stats();
            (bytes, psnr_sum / drag_frames as f64, n, wi)
        };

        let (fixed_bytes, fixed_psnr, _, _) = run(0);
        let (adapt_bytes, adapt_psnr, narrow_frames, wide_frames) = run(X264_ADAPTIVE_ME_NARROW);
        set_x264_adaptive_me_narrow(X264_ADAPTIVE_ME_NARROW);

        assert_eq!(
            narrow_frames, 0,
            "video+dragSmall narrowed unexpectedly: narrow={narrow_frames}, wide={wide_frames}"
        );
        assert!(
            adapt_bytes * 200 <= fixed_bytes * 201,
            "video+dragSmall bytes regressed: adapt={adapt_bytes}B vs fixed={fixed_bytes}B"
        );
        assert!(
            adapt_psnr + 0.05 >= fixed_psnr,
            "video+dragSmall window Y-PSNR regressed: adapt={adapt_psnr:.2} dB vs fixed={fixed_psnr:.2} dB"
        );
    }

    /// After a wide drag decision, the classifier holds wide for `WIDE_HOLD_FRAMES` without
    /// searching, refreshes its thumbnail on the last held frame, and narrows once motion stops.
    #[test]
    fn x264_adaptive_me_range_wide_hold_skips_and_refreshes_thumb() {
        let (w, h) = (640usize, 360usize);
        let win = Canvas::new(192, 128);
        let desktop = vec![64u8; w * h * 4];
        let to_y = |left: usize, top: usize| -> Vec<u8> {
            let mut bgra = desktop.clone();
            for (y, row) in win.bgra.as_chunks::<{ 192 * 4 }>().0.iter().enumerate() {
                let at = ((top + y) * w + left) * 4;
                bgra[at..at + row.len()].copy_from_slice(row);
            }
            let mut y_plane = vec![0u8; w * h];
            for i in 0..w * h {
                let b = u32::from(bgra[i * 4]);
                let g = u32::from(bgra[i * 4 + 1]);
                let r = u32::from(bgra[i * 4 + 2]);
                y_plane[i] = (((66 * r + 129 * g + 25 * b + 128) >> 8) + 16) as u8;
            }
            y_plane
        };
        let mb_w = w.div_ceil(16);
        let mb_h = h.div_ceil(16);
        let dirty_mb = |a: &[u8], b: &[u8]| -> Vec<u8> {
            let mut info = vec![1u8; mb_w * mb_h];
            for mby in 0..mb_h {
                for mbx in 0..mb_w {
                    'blk: for y in (mby * 16)..((mby + 1) * 16).min(h) {
                        let off = y * w + mbx * 16;
                        let end = (off + 16).min(y * w + w);
                        if a[off..end] != b[off..end] {
                            info[mby * mb_w + mbx] = 0;
                            break 'blk;
                        }
                    }
                }
            }
            info
        };

        let mut cls =
            AdaptiveMeRange::new(w as i32, h as i32, X264_ME_RANGE, X264_ADAPTIVE_ME_NARROW);
        let y0 = to_y(80, 80);
        assert_eq!(
            cls.classify(&LumaFrame {
                y_plane: &y0,
                stride: w,
                bit_depth: 8,
                mb_info: &[],
                is_idr: true,
            }),
            X264_ME_RANGE
        );
        assert_eq!(cls.wide_hold_left, 0, "IDR must not arm wide hold");

        let y1 = to_y(192, 80);
        let mb1 = dirty_mb(&y0, &y1);
        assert_eq!(
            cls.classify(&LumaFrame {
                y_plane: &y1,
                stride: w,
                bit_depth: 8,
                mb_info: &mb1,
                is_idr: false,
            }),
            X264_ME_RANGE
        );
        assert_eq!(
            cls.wide_hold_left, 0,
            "first steady jump locks consensus velocity without arming wide hold"
        );

        let y2 = to_y(192, 176);
        let mb2 = dirty_mb(&y1, &y2);
        assert_eq!(
            cls.classify(&LumaFrame {
                y_plane: &y2,
                stride: w,
                bit_depth: 8,
                mb_info: &mb2,
                is_idr: false,
            }),
            X264_ME_RANGE
        );
        assert_eq!(cls.wide_hold_left, WIDE_HOLD_FRAMES);

        let mut prev_y = y2;
        let mut cur_x = 192usize;
        for step in 0..WIDE_HOLD_FRAMES {
            cur_x += 2;
            let next_y = to_y(cur_x, 176);
            let mb = dirty_mb(&prev_y, &next_y);
            assert_eq!(
                cls.classify(&LumaFrame {
                    y_plane: &next_y,
                    stride: w,
                    bit_depth: 8,
                    mb_info: &mb,
                    is_idr: false,
                }),
                X264_ME_RANGE,
                "held frame {step} must stay wide"
            );
            prev_y = next_y;
        }
        assert_eq!(cls.wide_hold_left, 0);

        let y_after = to_y(cur_x + 2, 176);
        let mb_after = dirty_mb(&prev_y, &y_after);
        assert_eq!(
            cls.classify(&LumaFrame {
                y_plane: &y_after,
                stride: w,
                bit_depth: 8,
                mb_info: &mb_after,
                is_idr: false,
            }),
            X264_ADAPTIVE_ME_NARROW,
            "first frame after hold must narrow on small motion using refreshed thumbnail"
        );
    }

    /// Steady 40 px/frame scroll inside a non-maximized window (< 75% dirty) must lock consensus
    /// velocity on frame 1 without arming wide hold and stay narrow for >= 80% of frames.
    #[test]
    fn x264_adaptive_me_range_narrows_on_partial_window_scroll() {
        let (w, h) = (1280usize, 720usize);
        let (win_w, win_h) = (640usize, 540usize);
        let (left, top) = (64usize, 64usize);
        let desktop = vec![48u8; w * h * 4];
        let scroll_canvas = Canvas::new(win_w, win_h * 4);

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
            video_cbr_mode: false,
            video_crf: 25,
            ..Default::default()
        });
        let (mut frame, mut prev) = (desktop.clone(), vec![0u8; w * h * 4]);
        let mut win_frame = vec![0u8; win_w * win_h * 4];
        for t in 0..25 {
            frame.copy_from_slice(&desktop);
            scroll_canvas.frame(&mut win_frame, win_h, t * 40, false);
            for (y, row) in win_frame.chunks_exact(win_w * 4).enumerate() {
                let at = ((top + y) * w + left) * 4;
                frame[at..at + row.len()].copy_from_slice(row);
            }
            let changed = changed_blocks(&frame, &prev, w, h);
            prev.copy_from_slice(&frame);
            let _ = pipeline.process_reported(&frame, w * 4, &changed);
        }
        let (narrow_p, wide_p) = take_adaptive_me_stats();
        assert!(
            narrow_p * 100 >= (narrow_p + wide_p) * 80,
            "partial-window scroll narrow admission too low: narrow={narrow_p}, wide={wide_p}"
        );
    }

    #[test]
    fn x264_adaptive_me_range_narrows_on_video_and_scroll() {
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

    #[test]
    fn x264_adaptive_me_range_handles_10bit_and_444() {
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
}
