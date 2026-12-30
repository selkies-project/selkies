/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Lossless PNG still-screen overlay compositor for Selkies `0x08` [`StillTileUpdate`] messages.
//!
//! When a streamed desktop region settles, Selkies sends lossless PNG tiles (`0x08`) over the
//! lossy video stream so text and UI edges render pixel-exact. [`StillOverlayCompositor`] decodes
//! incoming tiles into a persistent RGBA8 overlay plane paired with a per-pixel coverage mask,
//! clears invalidated rectangles when motion resumes, resets the overlay on stream reconfiguration,
//! and paints active still pixels directly onto the decoded video frame.

use std::io::Cursor;
use std::sync::atomic::{AtomicU64, Ordering};

use png::{ColorType, Decoder, Limits, Transformations};

use crate::decode::frame::{MAX_DECODED_DIMENSION, checked_rgba_buffer_len, validate_dimensions};
use crate::stills::StillChange;
use crate::types::{ClientCoreError, Result, StillTileUpdate};

/// Maximum memory budget allocated by `png::Decoder` for a single still tile (64 MiB).
const MAX_PNG_DECODE_MEMORY_BYTES: usize = 64 * 1024 * 1024;

/// Side of the blocks PixelFlux counts damage and still tiles in, in pixels.
const BLOCK: usize = 16;

/// A tile's pixels, and where in the frame they go.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DrawnTile {
    stamp: u32,
    frame: (u32, u32),
    at: (u32, u32),
    size: (u32, u32),
    pixels: Vec<u8>,
}

impl DrawnTile {
    /// Decodes a tile.
    ///
    /// # Errors
    ///
    /// Returns [`ClientCoreError::Codec`] for one whose picture is broken or does not fit the
    /// frame, or an update that is no tile.
    pub fn decode(update: &StillTileUpdate) -> Result<Self> {
        let StillTileUpdate::Tile {
            stamp,
            frame_width,
            frame_height,
            rect,
            png,
            ..
        } = update
        else {
            return Err(ClientCoreError::Codec("no tile".to_owned()));
        };
        let width = u32::from(*frame_width);
        let height = u32::from(*frame_height);
        validate_dimensions(width, height)?;
        if png.is_empty() {
            return Err(ClientCoreError::Codec(
                "empty PNG still tile payload".to_owned(),
            ));
        }

        let rx = u32::from(rect[0]);
        let ry = u32::from(rect[1]);
        let rw = u32::from(rect[2]);
        let rh = u32::from(rect[3]);
        if rx >= width || ry >= height {
            return Err(ClientCoreError::Codec(format!(
                "still tile origin ({rx}, {ry}) is outside {width}x{height} frame"
            )));
        }
        if rw > 0 && rx.checked_add(rw).is_none_or(|end| end > width) {
            return Err(ClientCoreError::Codec(format!(
                "still tile rect [{rx}, {ry}, {rw}, {rh}] exceeds frame width {width}"
            )));
        }
        if rh > 0 && ry.checked_add(rh).is_none_or(|end| end > height) {
            return Err(ClientCoreError::Codec(format!(
                "still tile rect [{rx}, {ry}, {rw}, {rh}] exceeds frame height {height}"
            )));
        }

        let (tile_w, tile_h, tile_rgba) = decode_png_rgba8(png)?;
        if rx.checked_add(tile_w).is_none_or(|end| end > width)
            || ry.checked_add(tile_h).is_none_or(|end| end > height)
        {
            return Err(ClientCoreError::Codec(format!(
                "decoded PNG tile {tile_w}x{tile_h} at ({rx}, {ry}) exceeds {width}x{height} frame"
            )));
        }
        if (rw > 0 && tile_w != rw) || (rh > 0 && tile_h != rh) {
            return Err(ClientCoreError::Codec(format!(
                "decoded PNG tile {tile_w}x{tile_h} disagrees with header rect {rw}x{rh}"
            )));
        }
        Ok(Self {
            stamp: *stamp,
            frame: (width, height),
            at: (rx, ry),
            size: (tile_w, tile_h),
            pixels: tile_rgba,
        })
    }
}

/// Maintains the lossless RGBA8 still-screen overlay and active-pixel mask for one display stream.
///
/// Active overlay pixels replace the underlying lossy video pixels verbatim during
/// [`Self::composite_onto`], preserving exact lossless colors without double-blending.
#[derive(Clone, Debug, Default)]
pub struct StillOverlayCompositor {
    width: u32,
    height: u32,
    pixels: Vec<u8>,
    mask: Vec<u8>,
    active_pixels: usize,
    last_stamp: u32,
    serial: u64,
    /// A reset starts a new sequence even at the same or a lower stamp after a server restart.
    reset_at: Option<i64>,
    /// Latest observed frame, which can be ahead of the last tile drawn.
    newest: Option<i64>,
    /// Last change to each block, including clears that arrived before its first tile.
    updated_at: Vec<i64>,
}

impl StillOverlayCompositor {
    /// Creates an empty still-screen overlay compositor.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the current overlay canvas `(width, height)` in pixels.
    #[must_use]
    pub const fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Returns `true` when at least one lossless still-screen pixel is currently active.
    #[must_use]
    pub const fn has_active_overlay(&self) -> bool {
        self.active_pixels > 0
    }

    /// Returns the number of active lossless overlay pixels currently masked in.
    #[must_use]
    pub const fn active_pixel_count(&self) -> usize {
        self.active_pixels
    }

    /// Returns the most recent wire frame stamp applied to the overlay.
    #[must_use]
    pub const fn last_stamp(&self) -> u32 {
        self.last_stamp
    }

    /// Identifies the active picture across displays and reconnects.
    ///
    /// The server can repeat a stamp with the same number of active pixels in
    /// different places. Give a texture a new serial when a tile paints any
    /// block or a clear removes pixels. An empty overlay needs no texture.
    #[must_use]
    pub const fn serial(&self) -> Option<u64> {
        if self.has_active_overlay() {
            Some(self.serial)
        } else {
            None
        }
    }

    /// Clears all active overlay pixels while preserving allocated canvas dimensions.
    pub fn clear(&mut self) {
        self.pixels.fill(0);
        self.mask.fill(0);
        self.active_pixels = 0;
    }

    fn reset_canvas(&mut self, width: u32, height: u32) -> Result<()> {
        if width == 0 || height == 0 {
            self.width = 0;
            self.height = 0;
            self.pixels.clear();
            self.mask.clear();
            self.updated_at.clear();
            self.active_pixels = 0;
            return Ok(());
        }
        let (_, rgba_len) = checked_rgba_buffer_len(width, height)?;
        let pixel_count = rgba_len / 4;
        self.width = width;
        self.height = height;
        self.pixels.clear();
        self.pixels.resize(rgba_len, 0);
        self.mask.clear();
        self.mask.resize(pixel_count, 0);
        let blocks = (width as usize).div_ceil(BLOCK) * (height as usize).div_ceil(BLOCK);
        self.updated_at.clear();
        self.updated_at.resize(blocks, i64::MIN);
        self.active_pixels = 0;
        Ok(())
    }

    /// Extend a wire stamp around the newest observation. An update in flight must be
    /// less than half a turn old, but the last change of a block can be much older.
    fn extend(&mut self, stamp: u32) -> Option<i64> {
        let base = self.newest.unwrap_or(i64::from(stamp));
        let frame = base + i64::from(stamp.wrapping_sub(base as u32).cast_signed());
        if self.reset_at.is_some_and(|at| frame < at) {
            return None;
        }
        self.newest = Some(base.max(frame));
        Some(frame)
    }

    /// Applies one Selkies `0x08` [`StillTileUpdate`] (`Tile`, `Clear`, or `Reset`).
    ///
    /// # Errors
    ///
    /// Returns [`ClientCoreError::Codec`] if frame or tile dimensions exceed
    /// [`MAX_DECODED_DIMENSION`], a tile rectangle falls outside the declared frame bounds, or the
    /// PNG payload is corrupt or truncated.
    pub fn apply(&mut self, update: &StillTileUpdate) -> Result<()> {
        match update {
            StillTileUpdate::Reset {
                stamp,
                frame_width,
                frame_height,
            } => {
                let width = u32::from(*frame_width);
                let height = u32::from(*frame_height);
                self.reset_canvas(width, height)?;
                self.reset_at = Some(i64::from(*stamp));
                self.newest = self.reset_at;
                self.last_stamp = *stamp;
                Ok(())
            }
            StillTileUpdate::Clear {
                stamp,
                frame_width,
                frame_height,
                rects,
            } => {
                let width = u32::from(*frame_width);
                let height = u32::from(*frame_height);
                let Some(frame) = self.extend(*stamp) else {
                    return Ok(());
                };
                if width > 0 && height > 0 {
                    validate_dimensions(width, height)?;
                    if self.width != width || self.height != height {
                        self.reset_canvas(width, height)?;
                    }
                }
                for rect in rects {
                    self.update_rect(frame, rect.map(u32::from), None);
                }
                self.last_stamp = *stamp;
                Ok(())
            }
            StillTileUpdate::End { .. } => Ok(()),
            StillTileUpdate::Tile { .. } => self.draw(&DrawnTile::decode(update)?),
        }
    }

    /// Does one thing to the still picture.
    ///
    /// # Errors
    ///
    /// Returns [`ClientCoreError::Codec`] where the frame is of no size a picture has.
    pub fn change(&mut self, change: &StillChange) -> Result<()> {
        match change {
            StillChange::Tile(tile) => self.draw(tile),
            StillChange::Without(update) => self.apply(update),
        }
    }

    /// Lays a tile over the picture.
    fn draw(&mut self, tile: &DrawnTile) -> Result<()> {
        let Some(frame) = self.extend(tile.stamp) else {
            return Ok(());
        };
        if (self.width, self.height) != tile.frame {
            self.reset_canvas(tile.frame.0, tile.frame.1)?;
        }
        let ((x, y), (width, height)) = (tile.at, tile.size);
        self.update_rect(frame, [x, y, width, height], Some(&tile.pixels));
        self.last_stamp = tile.stamp;
        Ok(())
    }

    /// Paints or clears only the blocks that have not changed since this frame.
    ///
    /// PixelFlux sends damage in whole blocks clipped at the frame edges. A clear can
    /// arrive between parts of a tile, before any pixels are active. Remember it even
    /// then so the rest of the tile can still be shown over the video.
    fn update_rect(&mut self, stamp: i64, rect: [u32; 4], pixels: Option<&[u8]>) {
        let [x, y, w, h] = rect.map(|v| v as usize);
        let stride = self.width as usize;
        let x_end = (x + w).min(stride);
        let y_end = (y + h).min(self.height as usize);
        if x >= x_end || y >= y_end {
            return;
        }

        let before = self.active_pixels;
        let mut painted = false;
        let cols = stride.div_ceil(BLOCK);
        for by in y / BLOCK..y_end.div_ceil(BLOCK) {
            for bx in x / BLOCK..x_end.div_ceil(BLOCK) {
                let at = &mut self.updated_at[by * cols + bx];
                if *at > stamp {
                    continue;
                }
                *at = stamp;
                if pixels.is_none() && self.active_pixels == 0 {
                    continue;
                }
                painted |= pixels.is_some();
                let left = x.max(bx * BLOCK);
                let len = x_end.min((bx + 1) * BLOCK) - left;
                for row in y.max(by * BLOCK)..y_end.min((by + 1) * BLOCK) {
                    let start = row * stride + left;
                    let mask = &mut self.mask[start..start + len];
                    let dst = &mut self.pixels[start * 4..(start + len) * 4];
                    self.active_pixels -= mask.iter().filter(|&&m| m != 0).count();
                    if let Some(src) = pixels {
                        let offset = ((row - y) * w + left - x) * 4;
                        dst.copy_from_slice(&src[offset..offset + len * 4]);
                        mask.fill(1);
                        self.active_pixels += len;
                    } else {
                        dst.fill(0);
                        mask.fill(0);
                    }
                }
            }
        }
        if painted || self.active_pixels != before {
            static SERIAL: AtomicU64 = AtomicU64::new(0);
            self.serial = SERIAL.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Paints all active lossless still-screen overlay pixels onto a tightly packed RGBA8 target
    /// buffer of dimensions `w` x `h`.
    ///
    /// When no overlay pixels are active, this method returns immediately in O(1) time. If the
    /// target dimensions differ from the current overlay dimensions, only the overlapping
    /// top-left intersection is composited.
    ///
    /// # Errors
    ///
    /// Returns [`ClientCoreError::Codec`] if `w` or `h` exceed [`MAX_DECODED_DIMENSION`] or
    /// `dst_rgba` is smaller than `w * h * 4` bytes.
    pub fn composite_onto(&self, dst_rgba: &mut [u8], w: u32, h: u32) -> Result<()> {
        let (_, required_len) = checked_rgba_buffer_len(w, h)?;
        if dst_rgba.len() < required_len {
            return Err(ClientCoreError::Codec(format!(
                "destination RGBA buffer too small: got {} bytes, need {required_len} for {w}x{h}",
                dst_rgba.len()
            )));
        }
        if !self.has_active_overlay() || self.width == 0 || self.height == 0 {
            return Ok(());
        }

        let copy_w = usize::try_from(self.width.min(w)).unwrap_or(0);
        let copy_h = usize::try_from(self.height.min(h)).unwrap_or(0);
        let src_w = usize::try_from(self.width).unwrap_or(0);
        let dst_w = usize::try_from(w).unwrap_or(0);

        for y in 0..copy_h {
            let src_row_px = y * src_w;
            let dst_row_px = y * dst_w;
            let mask_row = &self.mask[src_row_px..src_row_px + copy_w];
            let mut x = 0usize;
            while x < copy_w {
                if mask_row[x] == 0 {
                    x += 1;
                    continue;
                }
                let run_start = x;
                while x < copy_w && mask_row[x] != 0 {
                    x += 1;
                }
                let run_bytes = (x - run_start) * 4;
                let src_off = (src_row_px + run_start) * 4;
                let dst_off = (dst_row_px + run_start) * 4;
                dst_rgba[dst_off..dst_off + run_bytes]
                    .copy_from_slice(&self.pixels[src_off..src_off + run_bytes]);
            }
        }
        Ok(())
    }
}

fn decode_png_rgba8(bytes: &[u8]) -> Result<(u32, u32, Vec<u8>)> {
    let limits = Limits {
        bytes: MAX_PNG_DECODE_MEMORY_BYTES,
    };
    let mut decoder = Decoder::new_with_limits(Cursor::new(bytes), limits);
    decoder.set_transformations(Transformations::EXPAND | Transformations::STRIP_16);

    let mut reader = decoder
        .read_info()
        .map_err(|err| ClientCoreError::Codec(format!("PNG still tile header error: {err}")))?;
    let info = reader.info();
    let width = info.width;
    let height = info.height;
    validate_dimensions(width, height)?;

    let out_size = reader
        .output_buffer_size()
        .ok_or_else(|| ClientCoreError::Codec("PNG output buffer size overflow".to_owned()))?;
    if out_size > MAX_PNG_DECODE_MEMORY_BYTES {
        return Err(ClientCoreError::Codec(format!(
            "PNG tile decoded size {out_size} exceeds safety limit {MAX_PNG_DECODE_MEMORY_BYTES}"
        )));
    }

    let mut raw = vec![0u8; out_size];
    let frame_info = reader
        .next_frame(&mut raw)
        .map_err(|err| ClientCoreError::Codec(format!("PNG still tile decode error: {err}")))?;
    let data = &raw[..frame_info.buffer_size()];
    let (_, rgba_len) = checked_rgba_buffer_len(frame_info.width, frame_info.height)?;
    let pixel_count = rgba_len / 4;

    let rgba = match frame_info.color_type {
        ColorType::Rgba => {
            if data.len() != rgba_len {
                return Err(ClientCoreError::Codec(
                    "PNG RGBA output size mismatch".to_owned(),
                ));
            }
            data.to_vec()
        }
        ColorType::Rgb => {
            if data.len() != pixel_count * 3 {
                return Err(ClientCoreError::Codec(
                    "PNG RGB output size mismatch".to_owned(),
                ));
            }
            let mut out = Vec::with_capacity(rgba_len);
            for rgb in data.as_chunks::<3>().0 {
                out.extend_from_slice(&[rgb[0], rgb[1], rgb[2], 255]);
            }
            out
        }
        ColorType::Grayscale => {
            if data.len() != pixel_count {
                return Err(ClientCoreError::Codec(
                    "PNG grayscale output size mismatch".to_owned(),
                ));
            }
            let mut out = Vec::with_capacity(rgba_len);
            for &g in data {
                out.extend_from_slice(&[g, g, g, 255]);
            }
            out
        }
        ColorType::GrayscaleAlpha => {
            if data.len() != pixel_count * 2 {
                return Err(ClientCoreError::Codec(
                    "PNG grayscale-alpha output size mismatch".to_owned(),
                ));
            }
            let mut out = Vec::with_capacity(rgba_len);
            for ga in data.as_chunks::<2>().0 {
                out.extend_from_slice(&[ga[0], ga[0], ga[0], ga[1]]);
            }
            out
        }
        ColorType::Indexed => {
            return Err(ClientCoreError::Codec(
                "unexpected unexpanded indexed PNG after EXPAND transformation".to_owned(),
            ));
        }
    };

    if frame_info.width > MAX_DECODED_DIMENSION || frame_info.height > MAX_DECODED_DIMENSION {
        return Err(ClientCoreError::Codec(
            "decoded PNG frame exceeds max dimensions".to_owned(),
        ));
    }

    Ok((frame_info.width, frame_info.height, rgba))
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;

    use super::*;

    fn encode_test_png_rgba(width: u32, height: u32, rgba: &[u8]) -> Bytes {
        let mut out = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut out, width, height);
            encoder.set_color(ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().expect("write PNG header");
            writer.write_image_data(rgba).expect("write PNG pixels");
        }
        Bytes::from(out)
    }

    #[test]
    fn still_overlay_tile_composite_clear_and_reset_are_pixel_exact() {
        let mut comp = StillOverlayCompositor::new();
        let (frame_w, frame_h) = (16u16, 16u16);

        // Build a 4x4 bright green tile placed at (4, 6).
        let tile_px = [10u8, 220, 45, 255];
        let tile_rgba: Vec<u8> = tile_px.iter().copied().cycle().take(4 * 4 * 4).collect();
        let tile_png = encode_test_png_rgba(4, 4, &tile_rgba);

        comp.apply(&StillTileUpdate::Tile {
            stamp: 7,
            frame_width: frame_w,
            frame_height: frame_h,
            rect: [4, 6, 4, 4],
            more: false,
            png: tile_png,
        })
        .expect("apply tile");

        assert!(comp.has_active_overlay());
        assert_eq!(comp.active_pixel_count(), 16);
        assert_eq!(comp.last_stamp(), 7);

        // Composite onto a solid dark-red base video frame.
        let base_px = [120u8, 20, 30, 255];
        let mut frame: Vec<u8> = base_px.iter().copied().cycle().take(16 * 16 * 4).collect();
        comp.composite_onto(&mut frame, 16, 16)
            .expect("composite tile");

        for y in 0..16usize {
            for x in 0..16usize {
                let off = (y * 16 + x) * 4;
                let expected = if (4..8).contains(&x) && (6..10).contains(&y) {
                    tile_px
                } else {
                    base_px
                };
                assert_eq!(&frame[off..off + 4], &expected, "mismatch at ({x}, {y})");
            }
        }

        // Clear the right half of the tile: [6, 6, 2, 4].
        comp.apply(&StillTileUpdate::Clear {
            stamp: 8,
            frame_width: frame_w,
            frame_height: frame_h,
            rects: vec![[6, 6, 2, 4]],
        })
        .expect("apply clear");
        assert_eq!(comp.active_pixel_count(), 8);

        let mut frame2: Vec<u8> = base_px.iter().copied().cycle().take(16 * 16 * 4).collect();
        comp.composite_onto(&mut frame2, 16, 16)
            .expect("composite after clear");
        for y in 0..16usize {
            for x in 0..16usize {
                let off = (y * 16 + x) * 4;
                let expected = if (4..6).contains(&x) && (6..10).contains(&y) {
                    tile_px
                } else {
                    base_px
                };
                assert_eq!(
                    &frame2[off..off + 4],
                    &expected,
                    "post-clear mismatch at ({x}, {y})"
                );
            }
        }

        // Reset clears the entire overlay cleanly.
        comp.apply(&StillTileUpdate::Reset {
            stamp: 9,
            frame_width: frame_w,
            frame_height: frame_h,
        })
        .expect("apply reset");
        assert!(!comp.has_active_overlay());
        assert_eq!(comp.active_pixel_count(), 0);
        assert_eq!(comp.last_stamp(), 9);

        let mut frame3: Vec<u8> = base_px.iter().copied().cycle().take(16 * 16 * 4).collect();
        comp.composite_onto(&mut frame3, 16, 16)
            .expect("composite after reset");
        for px in frame3.as_chunks::<4>().0 {
            assert_eq!(px, &base_px);
        }
    }

    #[test]
    fn a_late_tile_leaves_the_cleared_block_to_the_video() {
        let mut comp = StillOverlayCompositor::new();
        let pixels: Vec<_> = (0..16)
            .flat_map(|y| (0..48).map(move |x| [x, y, 0, 255]))
            .collect();
        let tile = |stamp| StillTileUpdate::Tile {
            stamp,
            frame_width: 48,
            frame_height: 16,
            rect: [0, 0, 48, 16],
            more: false,
            png: encode_test_png_rgba(48, 16, pixels.as_flattened()),
        };
        comp.apply(&StillTileUpdate::Clear {
            stamp: 4,
            frame_width: 48,
            frame_height: 16,
            rects: vec![[16, 0, 16, 16]],
        })
        .expect("clear before the tile is complete");
        comp.apply(&tile(2)).expect("the rest of the tile");

        let video = [10, 20, 30, 255];
        let mut frame = [video; 48 * 16];
        comp.composite_onto(frame.as_flattened_mut(), 48, 16)
            .expect("composite");
        for (i, pixel) in frame.iter().enumerate() {
            let changed = (16..32).contains(&(i % 48));
            assert_eq!(*pixel, if changed { video } else { pixels[i] }, "pixel {i}");
        }
        assert_eq!(comp.active_pixel_count(), 32 * 16);

        comp.apply(&tile(4)).expect("a tile from the changed frame");
        assert_eq!(comp.active_pixel_count(), 48 * 16);
    }

    #[test]
    fn only_a_tile_that_paints_or_a_clear_that_removes_pixels_changes_the_texture() {
        let mut comp = StillOverlayCompositor::new();
        let tile = |x| StillTileUpdate::Tile {
            stamp: 2,
            frame_width: 48,
            frame_height: 16,
            rect: [x, 0, 16, 16],
            more: false,
            png: encode_test_png_rgba(16, 16, &[255; 16 * 16 * 4]),
        };
        let clear = StillTileUpdate::Clear {
            stamp: 3,
            frame_width: 48,
            frame_height: 16,
            rects: vec![[0, 0, 16, 16]],
        };
        comp.apply(&tile(0)).unwrap();
        comp.apply(&tile(16)).unwrap();
        let first = comp.serial().unwrap();
        comp.apply(&clear).unwrap();
        let cleared = comp.serial().unwrap();
        assert_ne!(cleared, first);
        comp.apply(&clear).unwrap();
        comp.apply(&tile(0)).unwrap();
        assert_eq!(comp.serial(), Some(cleared));

        comp.apply(&tile(32)).unwrap();
        assert_eq!((comp.last_stamp(), comp.active_pixel_count()), (2, 512));
        assert_ne!(comp.serial(), Some(first));
        assert_ne!(comp.serial(), Some(cleared));
        comp.clear();
        assert_eq!(comp.serial(), None);
    }

    #[test]
    fn empty_clears_age_the_clock_without_touching_the_picture() {
        let mut comp = StillOverlayCompositor::new();
        let tile = |stamp| StillTileUpdate::Tile {
            stamp,
            frame_width: 32,
            frame_height: 16,
            rect: [0, 0, 32, 16],
            more: false,
            png: encode_test_png_rgba(32, 16, &[255; 32 * 16 * 4]),
        };
        let clear = |stamp, rects| StillTileUpdate::Clear {
            stamp,
            frame_width: 32,
            frame_height: 16,
            rects,
        };
        comp.apply(&StillTileUpdate::Reset {
            stamp: 1,
            frame_width: 32,
            frame_height: 16,
        })
        .unwrap();
        comp.apply(&tile(2)).unwrap();
        let serial = comp.serial();
        for stamp in [0x4000_0001, 0x8000_0001] {
            comp.apply(&clear(stamp, Vec::new())).unwrap();
            assert_eq!(comp.serial(), serial);
            assert_eq!(comp.active_pixel_count(), 512);
        }
        comp.apply(&clear(0x8000_0004, vec![[0, 0, 16, 16]]))
            .unwrap();
        assert_eq!(comp.active_pixel_count(), 256);
        comp.apply(&tile(0x8000_0003)).unwrap();
        assert_eq!(comp.active_pixel_count(), 256);
        comp.apply(&clear(0xc000_0001, Vec::new())).unwrap();
        comp.apply(&clear(1, Vec::new())).unwrap();
        comp.apply(&tile(2)).unwrap();
        assert_eq!(comp.active_pixel_count(), 512);
    }

    #[test]
    fn a_tile_from_before_a_reset_cannot_bring_the_old_size_back() {
        let mut comp = StillOverlayCompositor::new();
        comp.apply(&StillTileUpdate::Reset {
            stamp: 0,
            frame_width: 32,
            frame_height: 16,
        })
        .expect("reset as the stamp wraps");
        comp.apply(&StillTileUpdate::Tile {
            stamp: u32::MAX,
            frame_width: 16,
            frame_height: 16,
            rect: [0, 0, 16, 16],
            more: false,
            png: encode_test_png_rgba(16, 16, &[255; 16 * 16 * 4]),
        })
        .expect("late tile");
        assert_eq!(comp.dimensions(), (32, 16));
        assert!(!comp.has_active_overlay());
    }

    #[test]
    fn a_restarted_server_can_reset_at_an_earlier_stamp() {
        check_restarted_server(1000);
    }

    #[test]
    fn a_restarted_server_can_repeat_the_first_stamp() {
        check_restarted_server(1);
    }

    /// The compositor survives a reconnect, but a new server starts counting frames again.
    fn check_restarted_server(first: u32) {
        let reset = |stamp| StillTileUpdate::Reset {
            stamp,
            frame_width: 16,
            frame_height: 16,
        };
        let tile = |stamp, color: [u8; 4]| StillTileUpdate::Tile {
            stamp,
            frame_width: 16,
            frame_height: 16,
            rect: [0, 0, 16, 16],
            more: false,
            png: encode_test_png_rgba(16, 16, &color.repeat(16 * 16)),
        };
        let mut comp = StillOverlayCompositor::new();
        comp.apply(&reset(first)).expect("first server");
        comp.apply(&tile(1001, [255, 0, 0, 255])).expect("old tile");
        assert!(comp.has_active_overlay());

        comp.apply(&reset(1)).expect("new server");
        assert!(!comp.has_active_overlay());
        let green = [0, 255, 0, 255];
        comp.apply(&tile(2, green)).expect("new tile");
        let mut frame = [0; 16 * 16 * 4];
        comp.composite_onto(&mut frame, 16, 16).expect("composite");
        assert!(frame.as_chunks::<4>().0.iter().all(|px| *px == green));
    }

    #[test]
    fn still_overlay_rejects_corrupt_png_and_out_of_bounds_rects() {
        let mut comp = StillOverlayCompositor::new();
        assert!(
            comp.apply(&StillTileUpdate::Tile {
                stamp: 1,
                frame_width: 32,
                frame_height: 32,
                rect: [0, 0, 4, 4],
                more: false,
                png: Bytes::from_static(b"not a valid png"),
            })
            .is_err()
        );

        let tile_rgba = vec![255u8; 4 * 4 * 4];
        let tile_png = encode_test_png_rgba(4, 4, &tile_rgba);
        assert!(
            comp.apply(&StillTileUpdate::Tile {
                stamp: 2,
                frame_width: 16,
                frame_height: 16,
                rect: [14, 14, 4, 4],
                more: false,
                png: tile_png,
            })
            .is_err()
        );
    }

    #[test]
    fn still_overlay_expands_an_identity_palette_to_exact_opaque_grays() {
        let ramp: Vec<u8> = (0..=255).collect();
        let palette: Vec<u8> = ramp.iter().flat_map(|&v| [v; 3]).collect();
        let mut out = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut out, 256, 1);
            encoder.set_color(ColorType::Indexed);
            encoder.set_depth(png::BitDepth::Eight);
            encoder.set_palette(palette);
            let mut writer = encoder.write_header().expect("write indexed PNG header");
            writer.write_image_data(&ramp).expect("write gray ramp");
        }

        let mut comp = StillOverlayCompositor::new();
        comp.apply(&StillTileUpdate::Tile {
            stamp: 1,
            frame_width: 256,
            frame_height: 1,
            rect: [0, 0, 256, 1],
            more: false,
            png: Bytes::from(out),
        })
        .expect("apply indexed tile");

        let mut dst = [0; 256 * 4];
        comp.composite_onto(&mut dst, 256, 1)
            .expect("composite ramp");
        for (v, pixel) in ramp.into_iter().zip(dst.as_chunks::<4>().0) {
            assert_eq!(pixel, &[v, v, v, 255], "gray level {v}");
        }
    }

    #[test]
    fn still_overlay_decodes_rgb_png_tiles_and_clamps_clear_rects() {
        let mut out = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut out, 2, 2);
            encoder.set_color(ColorType::Rgb);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().expect("write RGB PNG header");
            writer
                .write_image_data(&[11, 22, 33, 44, 55, 66, 77, 88, 99, 100, 110, 120])
                .expect("write RGB PNG data");
        }

        let mut comp = StillOverlayCompositor::new();
        comp.apply(&StillTileUpdate::Tile {
            stamp: 3,
            frame_width: 8,
            frame_height: 8,
            rect: [2, 2, 2, 2],
            more: true,
            png: Bytes::from(out),
        })
        .expect("apply RGB tile");

        let mut dst = vec![0u8; 8 * 8 * 4];
        comp.composite_onto(&mut dst, 8, 8).expect("composite RGB");
        let off = (2 * 8 + 2) * 4;
        assert_eq!(&dst[off..off + 4], &[11, 22, 33, 255]);

        // Out-of-bounds clear rect must clamp safely without panicking.
        comp.apply(&StillTileUpdate::Clear {
            stamp: 4,
            frame_width: 8,
            frame_height: 8,
            rects: vec![[3, 3, 50, 50]],
        })
        .expect("clamped clear");
        assert_eq!(comp.active_pixel_count(), 3);

        // Undersized destination buffer must fail cleanly.
        let mut short = vec![0u8; 16];
        assert!(comp.composite_onto(&mut short, 8, 8).is_err());
    }
}
