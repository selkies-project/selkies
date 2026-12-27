/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Y-X banded visible region masks ("chop masks") for transparent click-through seamless mode.
//!
//! A [`ChopMask`] represents the canonical union of visible, non-background desktop regions
//! (layered windows, frames, popups, override-redirect surfaces, panels, and notifications) as
//! strictly disjoint, sorted horizontal bands (`[y0, y1)`) of strictly disjoint, sorted
//! horizontal spans (`[x0, x1)`). Adjacent spans on the same band are merged, and adjacent bands
//! with identical span lists are coalesced vertically.
//!
//! This representation handles arbitrary overlapping layered windows and non-square shapes
//! (L-shapes, rounded corners, cutouts, holes, and shaped X11 surfaces) cleanly, compresses
//! typical desktops to ~40-150 bytes, and feeds directly into both GPU masked rendering and
//! native OS click-through input regions without conversion or overdraw.
//!
//! ## Wire format (version 1)
//!
//! All integers are big-endian unsigned 16-bit values:
//! - `[0]`: version byte (`0x01`)
//! - `[1]`: flags byte (`0x00`, reserved)
//! - `[2..4]`: `width` in physical stream pixels (`1..=MAX_DIMENSION`)
//! - `[4..6]`: `height` in physical stream pixels (`1..=MAX_DIMENSION`)
//! - `[6..8]`: `band_count` (`0..=MAX_BANDS`)
//! - For each band (in strictly non-overlapping increasing Y order):
//!   - `y0: u16`, `y1: u16` (`y0 < y1 <= height`, `y0 >= prev_y1`)
//!   - `span_count: u16` (`1..=MAX_SPANS_PER_BAND`)
//!   - For each span (in strictly separated increasing X order):
//!     - `x0: u16`, `x1: u16` (`x0 < x1 <= width`, `x0 > prev_x1`)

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

/// The most rectangles one program's shape is read as; a finer one is taken as its bounds.
pub const MAX_SHAPE_RECTS: usize = 1024;

/// The most rectangles one frame's mask is made of.
pub const MAX_INPUT_RECTS: usize = 4096;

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
    ///
    /// Overlapping layered rectangles are merged cleanly and clipped to `[0, width) x [0, height)`.
    /// Empty or out-of-bounds rectangles are ignored.
    #[must_use]
    pub fn from_rects(width: u16, height: u16, rects: &[(i32, i32, i32, i32)]) -> Self {
        Self::banded(width, height, rects, false).unwrap_or_else(|| Self::full(width, height))
    }

    /// [`Self::from_rects`]; with `fits_wire`, `None` as soon as the union is known to be past
    /// what [`Self::encode`] takes.
    fn banded(
        width: u16,
        height: u16,
        rects: &[(i32, i32, i32, i32)],
        fits_wire: bool,
    ) -> Option<Self> {
        let w = width.min(MAX_DIMENSION);
        let h = height.min(MAX_DIMENSION);
        if w == 0 || h == 0 || rects.is_empty() {
            return Some(Self::empty(w, h));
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
            return Some(Self::empty(w, h));
        }

        ys.sort_unstable();
        ys.dedup();
        clipped.sort_unstable_by_key(|r| r.1);

        let mut bands: Vec<ChopBand> = Vec::new();
        let mut total = 0usize;
        // The rectangles that reach into the current band, and the first that has not begun.
        let mut active: Vec<(u16, u16, u16, u16)> = Vec::new();
        let mut next = 0usize;
        let mut merged_spans: Vec<ChopSpan> = Vec::new();

        for pair in ys.windows(2) {
            let (y0, y1) = (pair[0], pair[1]);
            active.retain(|r| r.3 > y0);
            while let Some(r) = clipped.get(next).filter(|r| r.1 <= y0) {
                active.push(*r);
                next += 1;
            }
            if active.is_empty() {
                continue;
            }
            active.sort_unstable();
            merged_spans.clear();
            for &(x0, _, x1, _) in &active {
                match merged_spans.last_mut() {
                    Some(last) if x0 <= last.x1 => last.x1 = last.x1.max(x1),
                    _ => merged_spans.push(ChopSpan { x0, x1 }),
                }
            }
            push_band(&mut bands, y0, y1, &merged_spans);
            total += merged_spans.len();
            if fits_wire
                && (merged_spans.len() > MAX_SPANS_PER_BAND
                    || bands.len() > MAX_BANDS
                    || total > 2 * MAX_TOTAL_RECTS)
            {
                return None;
            }
        }

        Some(Self {
            width: w,
            height: h,
            bands,
            insets: [0; 4],
        })
    }

    /// The wire payload of a frame made of shapes, each some of `rects`: `ends` holds for each
    /// shape in turn the index past its last rectangle.
    ///
    /// A program decides how fine its shapes are, and the mask is made on the compositor's thread
    /// for every frame. So where the shapes are too many or too fine for the wire, each is
    /// taken as its bounds, and a frame that is too much even then is taken whole. `None` is a
    /// frame without a size.
    #[must_use]
    pub fn encode_shapes(
        (width, height): (u16, u16),
        rects: &[(i32, i32, i32, i32)],
        ends: &[usize],
        insets: [u16; 4],
    ) -> Option<Vec<u8>> {
        let encoded = |rects: &[(i32, i32, i32, i32)]| {
            let few = rects.len() <= MAX_INPUT_RECTS;
            let mask = few.then(|| Self::banded(width, height, rects, true))??;
            mask.with_insets(insets).encode()
        };
        encoded(rects)
            .or_else(|| {
                let mut from = 0;
                let shapes = ends.iter().filter_map(|&end| {
                    let shape = rects.get(from..end)?;
                    from = end;
                    bounds_of(shape)
                });
                encoded(&shapes.collect::<Vec<_>>())
            })
            .or_else(|| Self::full(width, height).with_insets(insets).encode())
    }

    /// Builds a pixel-exact canonical Y-X banded mask from a per-pixel predicate.
    ///
    /// Intended for arbitrary non-square or alpha-cutout shapes (for example rounded CSD corners
    /// or compositor alpha buffers). Adjacent rows with identical spans coalesce into one band.
    ///
    /// Returns `None` for a shape of more than [`MAX_SHAPE_RECTS`] rectangles, or with more in one
    /// row than the wire takes, without looking at the rest of it: dithered or textured alpha has
    /// one for nearly every pixel, and is better taken as the bounds of what it is drawn in.
    #[must_use]
    pub fn from_alpha_rows(
        width: u16,
        height: u16,
        mut opaque_at: impl FnMut(u16, u16) -> bool,
    ) -> Option<Self> {
        let w = width.min(MAX_DIMENSION);
        let h = height.min(MAX_DIMENSION);
        if w == 0 || h == 0 {
            return Some(Self::empty(w, h));
        }
        let mut total = 0usize;
        let mut bands: Vec<ChopBand> = Vec::new();
        let mut spans: Vec<ChopSpan> = Vec::new();
        for y in 0..h {
            spans.clear();
            let mut run_start: Option<u16> = None;
            for x in 0..w {
                if opaque_at(x, y) {
                    if run_start.is_none() {
                        run_start = Some(x);
                    }
                } else if let Some(x0) = run_start.take() {
                    spans.push(ChopSpan { x0, x1: x });
                    if spans.len() > MAX_SPANS_PER_BAND {
                        return None;
                    }
                }
            }
            if let Some(x0) = run_start {
                spans.push(ChopSpan { x0, x1: w });
            }
            if !spans.is_empty() && push_band(&mut bands, y, y + 1, &spans) {
                total += spans.len();
                if total > MAX_SHAPE_RECTS {
                    return None;
                }
            }
        }
        Some(Self {
            width: w,
            height: h,
            bands,
            insets: [0; 4],
        })
    }

    /// Attaches reserved panel workarea insets `[top, bottom, left, right]` in physical output
    /// pixels so a seamless client can dynamically reserve matching host OS workarea.
    #[must_use]
    pub fn with_insets(mut self, insets: [u16; 4]) -> Self {
        self.insets = [
            insets[0].min(self.height),
            insets[1].min(self.height),
            insets[2].min(self.width),
            insets[3].min(self.width),
        ];
        self
    }

    /// Reserved panel workarea insets `[top, bottom, left, right]` in physical output pixels.
    #[must_use]
    pub const fn insets(&self) -> [u16; 4] {
        self.insets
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
    ///
    /// Returns `None` if the encoded payload would exceed [`MAX_CHOP_BYTES`] or [`MAX_BANDS`]
    /// (in which case callers should simplify or fall back to bounding boxes).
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
            let top = u16::from_be_bytes([bytes[pos], bytes[pos + 1]]).min(height);
            let bottom = u16::from_be_bytes([bytes[pos + 2], bytes[pos + 3]]).min(height);
            let left = u16::from_be_bytes([bytes[pos + 4], bytes[pos + 5]]).min(width);
            let right = u16::from_be_bytes([bytes[pos + 6], bytes[pos + 7]]).min(width);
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

/// The rectangle around `rects`.
fn bounds_of(rects: &[(i32, i32, i32, i32)]) -> Option<(i32, i32, i32, i32)> {
    let ends =
        |r: &(i32, i32, i32, i32)| (r.0, r.1, r.0.saturating_add(r.2), r.1.saturating_add(r.3));
    let (x0, y0, x1, y1) = rects
        .iter()
        .map(ends)
        .reduce(|a, b| (a.0.min(b.0), a.1.min(b.1), a.2.max(b.2), a.3.max(b.3)))?;
    Some((x0, y0, x1.saturating_sub(x0), y1.saturating_sub(y0)))
}

/// Appends a band, or grows the last one where it has the same spans; whether it was appended.
fn push_band(bands: &mut Vec<ChopBand>, y0: u16, y1: u16, spans: &[ChopSpan]) -> bool {
    if let Some(last) = bands.last_mut()
        && last.y1 == y0
        && last.spans.as_slice() == spans
    {
        last.y1 = y1;
        return false;
    }
    bands.push(ChopBand {
        y0,
        y1,
        spans: spans.to_vec(),
    });
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layered_overlapping_windows_merge_into_canonical_bands() {
        // Two overlapping windows forming an L/cross shape plus a detached notification.
        let mask = ChopMask::from_rects(
            1920,
            1080,
            &[
                (100, 100, 400, 300), // [100..500) x [100..400)
                (300, 200, 400, 300), // [300..700) x [200..500)
                (1600, 20, 300, 80),  // [1600..1900) x [20..100)
                (-50, 1050, 200, 80), // clipped to [0..150) x [1050..1080)
            ],
        );
        assert_eq!(mask.bands().len(), 5);
        assert!(mask.contains(150, 150));
        assert!(mask.contains(450, 250));
        assert!(mask.contains(650, 450));
        assert!(!mask.contains(650, 150));
        assert!(!mask.contains(150, 450));
        assert!(mask.contains(1750, 50));
        assert!(mask.contains(0, 1079));

        let wire = mask.encode().expect("encodes cleanly");
        assert!(wire.len() < 128, "compact wire size: {} bytes", wire.len());
        let decoded = ChopMask::decode(&wire).expect("decodes cleanly");
        assert_eq!(decoded, mask);
    }

    #[test]
    fn non_square_rounded_and_holed_shapes_round_trip_pixel_accurately() {
        // 32x32 circle with an 8x8 transparent hole in the center.
        let mask = ChopMask::from_alpha_rows(32, 32, |x, y| {
            let dx = i32::from(x) - 16;
            let dy = i32::from(y) - 16;
            let r2 = dx * dx + dy * dy;
            (16..=196).contains(&r2)
        })
        .expect("a circle is no fine shape");
        assert!(!mask.contains(16, 16), "center hole is transparent");
        assert!(mask.contains(16, 6), "ring is opaque");
        assert!(!mask.contains(0, 0), "outside circle is transparent");
        let wire = mask.encode().expect("encodes circle");
        assert_eq!(ChopMask::decode(&wire).expect("decodes circle"), mask);
    }

    #[test]
    fn malformed_chop_payloads_are_rejected() {
        assert!(ChopMask::decode(&[]).is_err());
        assert!(ChopMask::decode(&[0x02, 0, 0, 10, 0, 10, 0, 0]).is_err());
        assert!(ChopMask::decode(&[0x01, 0, 0, 0, 0, 10, 0, 0]).is_err());
        // Overlapping spans in a band.
        let bad_spans = [
            0x01, 0, 0, 100, 0, 100, 0, 1, // header: 100x100, 1 band
            0, 0, 0, 10, 0, 2, // band [0,10), 2 spans
            0, 5, 0, 20, // span [5,20)
            0, 20, 0, 30, // touching span [20,30) -> non-canonical
        ];
        assert!(ChopMask::decode(&bad_spans).is_err());
        // Trailing byte.
        let mut good = ChopMask::empty(100, 100).encode().unwrap();
        good.push(0xFF);
        assert!(ChopMask::decode(&good).is_err());
    }

    /// A dithered window is a rectangle for every other pixel, a million of them on a small screen.
    #[test]
    fn a_shape_finer_than_a_mask_is_given_up_after_its_first_rows() {
        let mut looked = 0u32;
        let dithered = ChopMask::from_alpha_rows(1920, 1080, |x, y| {
            looked += 1;
            (x + y) % 2 == 0
        });
        assert_eq!(dithered, None);
        assert!(looked <= 1920, "{looked} pixels");
        // Coarser, so that each row passes: the rows together do not.
        looked = 0;
        let striped = ChopMask::from_alpha_rows(1920, 1080, |x, y| {
            looked += 1;
            (x / 16 + y) % 2 == 0
        });
        assert_eq!(striped, None);
        assert!(looked <= 1920 * 20, "{looked} pixels");
    }

    #[test]
    fn shapes_past_the_wire_are_taken_as_their_bounds() {
        let speck = |n: i32| (100 + 2 * (n % 200), 100 + 2 * (n / 200), 1, 1);
        let plain = (1000, 50, 300, 200);
        let mut rects: Vec<_> = (0..MAX_INPUT_RECTS as i32).map(speck).collect();
        let ends = [rects.len(), rects.len() + 1];
        rects.push(plain);
        let insets = [10, 0, 0, 0];
        let wire = ChopMask::encode_shapes((1920, 1080), &rects, &ends, insets).unwrap();
        let mask = ChopMask::decode(&wire).unwrap();
        let bounds = [(100, 100, 399, 41), plain];
        assert_eq!(
            mask,
            ChopMask::from_rects(1920, 1080, &bounds).with_insets(insets)
        );
        // Few enough, yet too many beside each other for one band.
        let row: Vec<_> = (0..300).map(|n| (4 * n, 0, 2, 9)).collect();
        let wire = ChopMask::encode_shapes((1920, 1080), &row, &[300], [0; 4]).unwrap();
        let bounds = ChopMask::from_rects(1920, 1080, &[(0, 0, 1198, 9)]);
        assert_eq!(ChopMask::decode(&wire).unwrap(), bounds);
        // More shapes than rectangles are taken: the frame whole.
        let many: Vec<_> = (0..5000)
            .map(|n| (2 * (n % 900), 2 * (n / 900), 1, 1))
            .collect();
        let ends: Vec<_> = (1..=5000).collect();
        let wire = ChopMask::encode_shapes((1920, 1080), &many, &ends, [0; 4]).unwrap();
        assert_eq!(ChopMask::decode(&wire).unwrap(), ChopMask::full(1920, 1080));
    }

    #[test]
    fn a_union_holds_what_its_rectangles_hold() {
        let mut seed = 7u32;
        let mut next = |below: u32| {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            ((seed >> 16) % below) as i32
        };
        for _ in 0..50 {
            let rects: Vec<_> = (0..12)
                .map(|_| (next(50) - 5, next(40) - 5, next(25), next(20)))
                .collect();
            let mask = ChopMask::from_rects(48, 36, &rects);
            for (x, y) in (0..36).flat_map(|y| (0..48).map(move |x| (x, y))) {
                let hit = rects
                    .iter()
                    .any(|r| x >= r.0 && y >= r.1 && x < r.0 + r.2 && y < r.1 + r.3);
                assert_eq!(mask.contains(x, y), hit, "{x},{y} of {rects:?}");
            }
            assert_eq!(ChopMask::decode(&mask.encode().unwrap()).unwrap(), mask);
        }
    }
}
