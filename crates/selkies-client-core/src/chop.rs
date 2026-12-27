/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Y-X banded visible region masks ("chop masks") for transparent click-through seamless mode.
//!
//! Mirrors `pixelflux::chop` on the client side: decodes frame-attached chop masks from `0x04`
//! video frames and `0x03` JPEG frames, combines them with client UI interactive rectangles via
//! [`ChopMask::union_rects`], and exposes strictly disjoint rectangles for both GPU masked video
//! rendering and native OS click-through input regions.

/// Wire format version byte for Y-X banded chop masks.
pub const CHOP_WIRE_VERSION: u8 = 0x01;

/// Fixed byte header preceding the band list.
pub const CHOP_HEADER_LEN: usize = 8;

/// Maximum stream width or height accepted by a [`ChopMask`].
pub const MAX_DIMENSION: u16 = 16_384;

/// Maximum serialized byte size allowed for a single frame's chop payload.
pub const MAX_CHOP_BYTES: usize = 32_768;

/// Maximum number of horizontal bands accepted in one [`ChopMask`].
pub const MAX_BANDS: usize = 4096;

/// Maximum number of horizontal spans accepted in one band.
pub const MAX_SPANS_PER_BAND: usize = 256;

/// Maximum total disjoint rectangles accepted in one [`ChopMask`].
pub const MAX_TOTAL_RECTS: usize = 8192;

/// The most of a side that a bar of the session takes, in percent. The client reserves that much of
/// its user's own screen and lays the bar over every other program there, so it is no more than a
/// bar needs, whatever the server says.
const MOST_INSET: u32 = 15;

/// The most a bar takes of a picture `side` pixels long.
fn most_inset(side: u16) -> u16 {
    u16::try_from(u32::from(side) * MOST_INSET / 100).unwrap_or(0)
}

/// One disjoint rectangle in physical stream pixel coordinates.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct ChopRect {
    /// Left edge, inclusive.
    pub x: u16,
    /// Top edge, inclusive.
    pub y: u16,
    /// Width in pixels (always positive in a canonical mask).
    pub w: u16,
    /// Height in pixels (always positive in a canonical mask).
    pub h: u16,
}

/// One horizontal pixel span `[x0, x1)` within a [`ChopBand`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ChopSpan {
    /// Left edge, inclusive.
    pub x0: u16,
    /// Right edge, exclusive (`x1 > x0`).
    pub x1: u16,
}

/// One vertical slice `[y0, y1)` holding sorted, separated horizontal spans.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ChopBand {
    /// Top edge, inclusive.
    pub y0: u16,
    /// Bottom edge, exclusive (`y1 > y0`).
    pub y1: u16,
    /// Strictly sorted, non-touching horizontal spans (`spans[i].x1 < spans[i + 1].x0`).
    pub spans: Vec<ChopSpan>,
}

/// Header flag bit indicating an 8-byte `[top, bottom, left, right]` workarea inset trailer
/// follows the band list in physical output pixels.
pub const CHOP_FLAG_INSETS: u8 = 0x01;

/// Canonical Y-X banded union of visible desktop pixels for one output frame.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct ChopMask {
    width: u16,
    height: u16,
    bands: Vec<ChopBand>,
    /// Reserved bar workarea insets `[top, bottom, left, right]` in physical output pixels.
    insets: [u16; 4],
}

impl ChopMask {
    /// Creates an empty chop mask (all pixels transparent / click-through) for a frame of
    /// `width x height`.
    #[must_use]
    pub fn empty(width: u16, height: u16) -> Self {
        Self {
            width: width.min(MAX_DIMENSION),
            height: height.min(MAX_DIMENSION),
            bands: Vec::new(),
            insets: [0; 4],
        }
    }

    /// Creates a full-frame opaque chop mask covering `[0, width) x [0, height)`.
    #[must_use]
    pub fn full(width: u16, height: u16) -> Self {
        let w = width.min(MAX_DIMENSION);
        let h = height.min(MAX_DIMENSION);
        if w == 0 || h == 0 {
            return Self::empty(w, h);
        }
        Self {
            width: w,
            height: h,
            bands: vec![ChopBand {
                y0: 0,
                y1: h,
                spans: vec![ChopSpan { x0: 0, x1: w }],
            }],
            insets: [0; 4],
        }
    }

    /// Builds a canonical Y-X banded union from an arbitrary list of `(x, y, w, h)` rectangles.
    #[must_use]
    pub fn from_rects(width: u16, height: u16, rects: &[(i32, i32, i32, i32)]) -> Self {
        let w = width.min(MAX_DIMENSION);
        let h = height.min(MAX_DIMENSION);
        if w == 0 || h == 0 || rects.is_empty() {
            return Self::empty(w, h);
        }

        let max_x = i32::from(w);
        let max_y = i32::from(h);
        let mut clipped: Vec<(u16, u16, u16, u16)> = Vec::with_capacity(rects.len());
        let mut ys: Vec<u16> = Vec::with_capacity(rects.len().saturating_mul(2));

        for &(rx, ry, rw, rh) in rects {
            if rw <= 0 || rh <= 0 {
                continue;
            }
            let x0 = rx.clamp(0, max_x);
            let y0 = ry.clamp(0, max_y);
            let x1 = rx.saturating_add(rw).clamp(0, max_x);
            let y1 = ry.saturating_add(rh).clamp(0, max_y);
            if x1 <= x0 || y1 <= y0 {
                continue;
            }
            let (Ok(x0), Ok(y0), Ok(x1), Ok(y1)) = (
                u16::try_from(x0),
                u16::try_from(y0),
                u16::try_from(x1),
                u16::try_from(y1),
            ) else {
                continue;
            };
            clipped.push((x0, y0, x1, y1));
            ys.push(y0);
            ys.push(y1);
        }

        if clipped.is_empty() {
            return Self::empty(w, h);
        }

        ys.sort_unstable();
        ys.dedup();
        clipped.sort_unstable_by_key(|&(_, y0, ..)| y0);
        let mut below = clipped.into_iter().peekable();
        // Those the band lies in. Going through all of them for each would take a mask as large as one
        // may be a frame's time.
        let mut across: Vec<(ChopSpan, u16)> = Vec::new();

        let mut bands: Vec<ChopBand> = Vec::new();
        let mut row_spans: Vec<ChopSpan> = Vec::new();
        let mut merged_spans: Vec<ChopSpan> = Vec::new();

        for pair in ys.windows(2) {
            let (y0, y1) = (pair[0], pair[1]);
            if y1 <= y0 {
                continue;
            }
            across.retain(|&(_, end)| end > y0);
            while let Some((x0, _, x1, end)) = below.next_if(|&(_, begin, ..)| begin <= y0) {
                across.push((ChopSpan { x0, x1 }, end));
            }
            row_spans.clear();
            row_spans.extend(across.iter().map(|(span, _)| *span));
            if row_spans.is_empty() {
                continue;
            }
            row_spans.sort_unstable_by_key(|s| (s.x0, s.x1));
            merged_spans.clear();
            for span in &row_spans {
                if let Some(last) = merged_spans.last_mut()
                    && span.x0 <= last.x1
                {
                    if span.x1 > last.x1 {
                        last.x1 = span.x1;
                    }
                    continue;
                }
                merged_spans.push(*span);
            }
            push_band(&mut bands, y0, y1, &merged_spans);
        }

        Self {
            width: w,
            height: h,
            bands,
            insets: [0; 4],
        }
    }

    /// Attaches reserved panel workarea insets `[top, bottom, left, right]` in physical output
    /// pixels.
    #[must_use]
    pub fn with_insets(mut self, insets: [u16; 4]) -> Self {
        self.insets = [
            insets[0].min(most_inset(self.height)),
            insets[1].min(most_inset(self.height)),
            insets[2].min(most_inset(self.width)),
            insets[3].min(most_inset(self.width)),
        ];
        self
    }

    /// Reserved panel workarea insets `[top, bottom, left, right]` in physical output pixels.
    #[must_use]
    pub const fn insets(&self) -> [u16; 4] {
        self.insets
    }

    /// Returns a new mask combining this mask with additional `(x, y, w, h)` rectangles
    /// (for example local HUD controls or hover chrome that must remain clickable).
    #[must_use]
    pub fn union_rects(&self, extra: &[(i32, i32, i32, i32)]) -> Self {
        if extra.is_empty() {
            return self.clone();
        }
        let mut all: Vec<(i32, i32, i32, i32)> =
            Vec::with_capacity(self.rect_count().saturating_add(extra.len()));
        all.extend(self.iter_rects().map(|r| {
            (
                i32::from(r.x),
                i32::from(r.y),
                i32::from(r.w),
                i32::from(r.h),
            )
        }));
        all.extend_from_slice(extra);
        Self::from_rects(self.width, self.height, &all).with_insets(self.insets)
    }

    /// Stream width in physical pixels.
    #[must_use]
    pub const fn width(&self) -> u16 {
        self.width
    }

    /// Stream height in physical pixels.
    #[must_use]
    pub const fn height(&self) -> u16 {
        self.height
    }

    /// Canonical horizontal bands in strictly increasing Y order.
    #[must_use]
    pub fn bands(&self) -> &[ChopBand] {
        &self.bands
    }

    /// Returns `true` when no visible pixels exist in the mask.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.bands.is_empty()
    }

    /// Returns the total number of disjoint rectangles in the mask.
    #[must_use]
    pub fn rect_count(&self) -> usize {
        self.bands.iter().map(|b| b.spans.len()).sum()
    }

    /// Iterates over every disjoint visible rectangle in Y-then-X order.
    pub fn iter_rects(&self) -> impl Iterator<Item = ChopRect> + '_ {
        self.bands.iter().flat_map(|band| {
            let y = band.y0;
            let h = band.y1 - band.y0;
            band.spans.iter().map(move |span| ChopRect {
                x: span.x0,
                y,
                w: span.x1 - span.x0,
                h,
            })
        })
    }

    /// Returns `true` when `(x, y)` lies inside a visible span.
    #[must_use]
    pub fn contains(&self, x: i32, y: i32) -> bool {
        let (Ok(x), Ok(y)) = (u16::try_from(x), u16::try_from(y)) else {
            return false;
        };
        if x >= self.width || y >= self.height {
            return false;
        }
        let Ok(band_idx) = self.bands.binary_search_by(|band| {
            if y < band.y0 {
                std::cmp::Ordering::Greater
            } else if y >= band.y1 {
                std::cmp::Ordering::Less
            } else {
                std::cmp::Ordering::Equal
            }
        }) else {
            return false;
        };
        self.bands[band_idx]
            .spans
            .binary_search_by(|span| {
                if x < span.x0 {
                    std::cmp::Ordering::Greater
                } else if x >= span.x1 {
                    std::cmp::Ordering::Less
                } else {
                    std::cmp::Ordering::Equal
                }
            })
            .is_ok()
    }

    /// Serializes this mask into the compact big-endian v1 wire format.
    #[must_use]
    pub fn encode(&self) -> Option<Vec<u8>> {
        if self.width == 0 || self.height == 0 || self.bands.len() > MAX_BANDS {
            return None;
        }
        let has_insets = self.insets != [0; 4];
        let mut total_bytes = CHOP_HEADER_LEN + if has_insets { 8 } else { 0 };
        let mut total_rects = 0usize;
        for band in &self.bands {
            if band.spans.is_empty() || band.spans.len() > MAX_SPANS_PER_BAND {
                return None;
            }
            total_rects = total_rects.checked_add(band.spans.len())?;
            if total_rects > MAX_TOTAL_RECTS {
                return None;
            }
            total_bytes = total_bytes
                .checked_add(6)?
                .checked_add(band.spans.len() * 4)?;
            if total_bytes > MAX_CHOP_BYTES {
                return None;
            }
        }

        let mut out = Vec::with_capacity(total_bytes);
        out.push(CHOP_WIRE_VERSION);
        out.push(if has_insets { CHOP_FLAG_INSETS } else { 0 });
        out.extend_from_slice(&self.width.to_be_bytes());
        out.extend_from_slice(&self.height.to_be_bytes());
        out.extend_from_slice(&u16::try_from(self.bands.len()).ok()?.to_be_bytes());
        for band in &self.bands {
            out.extend_from_slice(&band.y0.to_be_bytes());
            out.extend_from_slice(&band.y1.to_be_bytes());
            out.extend_from_slice(&u16::try_from(band.spans.len()).ok()?.to_be_bytes());
            for span in &band.spans {
                out.extend_from_slice(&span.x0.to_be_bytes());
                out.extend_from_slice(&span.x1.to_be_bytes());
            }
        }
        if has_insets {
            for edge in self.insets {
                out.extend_from_slice(&edge.to_be_bytes());
            }
        }
        Some(out)
    }

    /// Decodes and strictly validates a v1 wire payload.
    ///
    /// # Errors
    ///
    /// Returns a diagnostic message when the payload is truncated, oversized, carries trailing
    /// bytes, uses an unsupported version, or violates canonical ordering and bounds invariants.
    pub fn decode(bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() < CHOP_HEADER_LEN {
            return Err(format!("truncated chop header ({} bytes)", bytes.len()));
        }
        if bytes.len() > MAX_CHOP_BYTES {
            return Err(format!(
                "chop payload {} exceeds max {MAX_CHOP_BYTES}",
                bytes.len()
            ));
        }
        if bytes[0] != CHOP_WIRE_VERSION {
            return Err(format!("unsupported chop wire version 0x{:02x}", bytes[0]));
        }
        let flags = bytes[1];
        let width = u16::from_be_bytes([bytes[2], bytes[3]]);
        let height = u16::from_be_bytes([bytes[4], bytes[5]]);
        if width == 0 || height == 0 || width > MAX_DIMENSION || height > MAX_DIMENSION {
            return Err(format!("invalid chop dimensions {width}x{height}"));
        }
        let band_count = usize::from(u16::from_be_bytes([bytes[6], bytes[7]]));
        if band_count > MAX_BANDS {
            return Err(format!("chop band count {band_count} exceeds {MAX_BANDS}"));
        }

        let mut pos = CHOP_HEADER_LEN;
        let mut bands = Vec::with_capacity(band_count.min(64));
        let mut prev_y1 = 0u16;
        let mut total_rects = 0usize;

        for _ in 0..band_count {
            if pos + 6 > bytes.len() {
                return Err("truncated chop band header".to_owned());
            }
            let y0 = u16::from_be_bytes([bytes[pos], bytes[pos + 1]]);
            let y1 = u16::from_be_bytes([bytes[pos + 2], bytes[pos + 3]]);
            let span_count = usize::from(u16::from_be_bytes([bytes[pos + 4], bytes[pos + 5]]));
            pos += 6;

            if y0 >= y1 || y1 > height || y0 < prev_y1 {
                return Err(format!(
                    "non-canonical band [{y0}, {y1}) after {prev_y1} in height {height}"
                ));
            }
            if span_count == 0 || span_count > MAX_SPANS_PER_BAND {
                return Err(format!("invalid chop span count {span_count}"));
            }
            total_rects = total_rects.saturating_add(span_count);
            if total_rects > MAX_TOTAL_RECTS {
                return Err(format!("chop rect count exceeds {MAX_TOTAL_RECTS}"));
            }
            let span_bytes = span_count * 4;
            if pos + span_bytes > bytes.len() {
                return Err("truncated chop span list".to_owned());
            }

            let mut spans = Vec::with_capacity(span_count);
            let mut prev_x1: Option<u16> = None;
            for _ in 0..span_count {
                let x0 = u16::from_be_bytes([bytes[pos], bytes[pos + 1]]);
                let x1 = u16::from_be_bytes([bytes[pos + 2], bytes[pos + 3]]);
                pos += 4;
                if x0 >= x1 || x1 > width {
                    return Err(format!("invalid span [{x0}, {x1}) in width {width}"));
                }
                if prev_x1.is_some_and(|prev| x0 <= prev) {
                    return Err(format!("overlapping or touching spans near {x0}"));
                }
                prev_x1 = Some(x1);
                spans.push(ChopSpan { x0, x1 });
            }
            prev_y1 = y1;
            bands.push(ChopBand { y0, y1, spans });
        }

        let insets = if flags & CHOP_FLAG_INSETS != 0 {
            if pos + 8 > bytes.len() {
                return Err("truncated chop inset trailer".to_owned());
            }
            let top = u16::from_be_bytes([bytes[pos], bytes[pos + 1]]).min(most_inset(height));
            let bottom =
                u16::from_be_bytes([bytes[pos + 2], bytes[pos + 3]]).min(most_inset(height));
            let left = u16::from_be_bytes([bytes[pos + 4], bytes[pos + 5]]).min(most_inset(width));
            let right = u16::from_be_bytes([bytes[pos + 6], bytes[pos + 7]]).min(most_inset(width));
            pos += 8;
            [top, bottom, left, right]
        } else {
            [0; 4]
        };

        if pos != bytes.len() {
            return Err(format!("{} trailing chop bytes", bytes.len() - pos));
        }

        Ok(Self {
            width,
            height,
            bands,
            insets,
        })
    }
}

fn push_band(bands: &mut Vec<ChopBand>, y0: u16, y1: u16, spans: &[ChopSpan]) {
    if let Some(last) = bands.last_mut()
        && last.y1 == y0
        && last.spans.as_slice() == spans
    {
        last.y1 = y1;
        return;
    }
    bands.push(ChopBand {
        y0,
        y1,
        spans: spans.to_vec(),
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mask_is_all_its_rects_cover_and_nothing_else() {
        let mut state = 7_u32;
        let mut next = |below: u32| {
            state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            i32::try_from((state >> 16) % below).expect("small")
        };
        for _ in 0..50 {
            let rects: Vec<_> = (0..next(12))
                .map(|_| (next(48) - 4, next(48) - 4, next(20) - 2, next(20) - 2))
                .collect();
            let mask = ChopMask::from_rects(40, 40, &rects);
            for (x, y) in (0..40).flat_map(|x| (0..40).map(move |y| (x, y))) {
                let covered = rects
                    .iter()
                    .any(|&(rx, ry, w, h)| x >= rx && x < rx + w && y >= ry && y < ry + h);
                assert_eq!(mask.contains(x, y), covered, "{x},{y} of {rects:?}");
            }
        }
    }

    #[test]
    fn round_trip_and_union_with_hud_rects() {
        let base = ChopMask::from_rects(1280, 720, &[(100, 100, 400, 300), (350, 200, 300, 250)])
            .with_insets([52, 0, 0, 0]);
        let wire = base.encode().expect("encode");
        let parsed = ChopMask::decode(&wire).expect("decode");
        assert_eq!(parsed, base);
        assert_eq!(parsed.insets(), [52, 0, 0, 0]);

        let with_hud = parsed.union_rects(&[(0, 0, 1280, 32)]);
        assert_eq!(with_hud.insets(), [52, 0, 0, 0]);
        assert!(with_hud.contains(640, 10));
        assert!(with_hud.contains(200, 200));
        assert!(!with_hud.contains(1000, 500));
    }

    #[test]
    fn rejects_invalid_wire_payloads() {
        assert!(ChopMask::decode(&[0x01, 0, 0, 10]).is_err());
        assert!(ChopMask::decode(&[0x01, 0, 0, 10, 0, 10, 0, 1]).is_err());
        assert!(ChopMask::decode(&[0x99, 0, 0, 10, 0, 10, 0, 0]).is_err());
    }

    #[test]
    fn a_server_cannot_have_its_bar_cover_the_users_screen() {
        // Header, no bands, and a bar as tall as the picture on each side.
        let mut wire = vec![CHOP_WIRE_VERSION, CHOP_FLAG_INSETS, 7, 128, 4, 56, 0, 0];
        for _ in 0..4 {
            wire.extend_from_slice(&u16::MAX.to_be_bytes());
        }
        let mask = ChopMask::decode(&wire).expect("decodes");
        assert_eq!((mask.width(), mask.height()), (1920, 1080));
        assert_eq!(mask.insets(), [162, 162, 288, 288]);
        let made = ChopMask::empty(1920, 1080).with_insets([1080, 0, 0, 0]);
        assert_eq!(made.insets(), [162, 0, 0, 0]);
        // A real one, at twice the size, is what it is.
        let bar = ChopMask::empty(1920, 1080).with_insets([0, 96, 0, 0]);
        assert_eq!(bar.insets(), [0, 96, 0, 0]);
    }
}
