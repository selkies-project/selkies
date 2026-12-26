/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Pure-Rust antialiased TrueType typography engine powered by `swash` with a persistent
//! `1024x1024` `Alpha8` GPU glyph atlas and bounded CPU raster cache.
//!
//! Six embedded TrueType faces (`NotoSans-Regular`, `NotoSans-Bold`, `NotoSansMono-Regular`,
//! `NotoSansMono-Bold`, `Phosphor`, and `PromptFont`) are loaded once per process via
//! [`OnceLock`]. Glyph bitmaps are rasterized on demand at half-pixel quantized sizes into a
//! bounded CPU cache (`MAX_CPU_GLYPHS = 4096`) and packed incrementally into a shared
//! `1024x1024` `Alpha8` GPU atlas (`GLYPH_ATLAS_TEX_ID = 1`) using [`UiTextureUpload::SubRect`]
//! updates so subsequent frames never re-upload the full atlas texture. When a GPU context is
//! restored, [`invalidate_gpu_atlas`] bumps the atlas epoch so the next frame cleanly emits a
//! [`UiTextureUpload::Full`] allocation and repopulates glyphs on demand.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use serde::{Deserialize, Serialize};
use swash::scale::{Render, ScaleContext, Source};
use swash::zeno::Format;
use swash::{FontRef, GlyphId};

use crate::batch::{UiTextureFormat, UiTextureId, UiTextureUpload};

/// Reserved GPU texture handle for the shared `1024x1024` `Alpha8` glyph atlas.
pub const GLYPH_ATLAS_TEX_ID: UiTextureId = 1;

/// Width and height in pixels of the persistent `Alpha8` GPU glyph atlas (`2048x2048` so 2x/3x
/// HiDPI mobile and Retina glyphs stay resident without mid-frame eviction).
pub const ATLAS_SIZE: u32 = 2048;

/// Maximum number of rasterized glyph bitmaps kept in the bounded CPU cache.
pub const MAX_CPU_GLYPHS: usize = 4096;

/// Gutter in pixels reserved around each packed glyph inside the GPU atlas to prevent linear
/// filtering bleed between neighboring glyphs.
const ATLAS_PADDING: u32 = 1;

static FONT_REGULAR: &[u8] = include_bytes!("../assets/fonts/NotoSans-Regular.ttf");
static FONT_BOLD: &[u8] = include_bytes!("../assets/fonts/NotoSans-Bold.ttf");
static FONT_MONO: &[u8] = include_bytes!("../assets/fonts/NotoSansMono-Regular.ttf");
static FONT_MONO_BOLD: &[u8] = include_bytes!("../assets/fonts/NotoSansMono-Bold.ttf");
static FONT_ICONS: &[u8] = include_bytes!("../assets/fonts/Phosphor.ttf");
static FONT_PROMPTS: &[u8] = include_bytes!("../assets/fonts/PromptFont.ttf");

/// Embedded TrueType typeface selector for proportional UI copy, telemetry readouts, vector
/// icons, and console/keyboard button prompts.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Face {
    /// Proportional Noto Sans Regular for body labels and primary interface text.
    #[default]
    Regular,
    /// Proportional Noto Sans Bold for headings, titles, and emphasized values.
    Bold,
    /// Monospaced Noto Sans Mono Regular for numeric telemetry, IP addresses, and code.
    Mono,
    /// Monospaced Noto Sans Mono Bold for badges, kickers, and keycap labels.
    MonoBold,
    /// Phosphor Regular vector UI icon set.
    Icons,
    /// PromptFont console gamepad and keyboard prompt glyph set.
    Prompts,
}

/// Vertical font metrics scaled to a requested pixel size.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FontMetrics {
    /// Distance from baseline to top of tallest ascenders in pixels.
    pub ascent: f32,
    /// Positive distance from baseline to bottom of descenders in pixels.
    pub descent: f32,
    /// Recommended extra inter-line spacing in pixels.
    pub leading: f32,
    /// Optical uppercase letter height above the baseline in pixels.
    pub cap_height: f32,
    /// Vertical baseline step between consecutive lines in pixels.
    pub line_height: f32,
}

/// Tightly cropped antialiased single-channel alpha glyph bitmap and layout metrics.
#[derive(Clone, Debug, PartialEq)]
pub struct RasterizedGlyph {
    /// Bitmap width in pixels (`0` for whitespace or invisible glyphs).
    pub width: u32,
    /// Bitmap height in pixels (`0` for whitespace or invisible glyphs).
    pub height: u32,
    /// Horizontal bearing from pen origin to left bitmap edge in pixels.
    pub left: i32,
    /// Vertical bearing from baseline up to top bitmap edge in pixels.
    pub top: i32,
    /// Horizontal pen advance in logical pixels.
    pub advance: f32,
    /// Tightly packed `width * height` alpha coverage bytes (`0..=255`).
    pub alpha: Vec<u8>,
}

/// Cached GPU atlas placement for one rasterized glyph.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AtlasGlyph {
    /// Normalized atlas coordinates `[u0, v0, u1, v1]`.
    pub uv: [f32; 4],
    /// Bitmap width in pixels (`0` for whitespace glyphs).
    pub width: u32,
    /// Bitmap height in pixels (`0` for whitespace glyphs).
    pub height: u32,
    /// Horizontal bearing from pen origin to left bitmap edge in pixels.
    pub left: i32,
    /// Vertical bearing from baseline up to top bitmap edge in pixels.
    pub top: i32,
    /// Horizontal pen advance in logical pixels.
    pub advance: f32,
}

/// Half-pixel quantized glyph lookup key shared by the CPU cache and GPU atlas.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct GlyphKey {
    face: Face,
    glyph_id: GlyphId,
    size_half_px: u16,
}

/// Process-wide table of parsed immutable `swash::FontRef` handles backed by static bytes.
struct SharedFonts {
    regular: FontRef<'static>,
    bold: FontRef<'static>,
    mono: FontRef<'static>,
    mono_bold: FontRef<'static>,
    icons: FontRef<'static>,
    prompts: FontRef<'static>,
}

impl SharedFonts {
    /// Initializes all six embedded TrueType faces once.
    fn load() -> Self {
        Self {
            regular: FontRef::from_index(FONT_REGULAR, 0).expect("valid NotoSans-Regular.ttf"),
            bold: FontRef::from_index(FONT_BOLD, 0).expect("valid NotoSans-Bold.ttf"),
            mono: FontRef::from_index(FONT_MONO, 0).expect("valid NotoSansMono-Regular.ttf"),
            mono_bold: FontRef::from_index(FONT_MONO_BOLD, 0).expect("valid NotoSansMono-Bold.ttf"),
            icons: FontRef::from_index(FONT_ICONS, 0).expect("valid Phosphor.ttf"),
            prompts: FontRef::from_index(FONT_PROMPTS, 0).expect("valid PromptFont.ttf"),
        }
    }

    /// Returns the immutable [`FontRef`] for `face`.
    fn get(&self, face: Face) -> FontRef<'static> {
        match face {
            Face::Regular => self.regular,
            Face::Bold => self.bold,
            Face::Mono => self.mono,
            Face::MonoBold => self.mono_bold,
            Face::Icons => self.icons,
            Face::Prompts => self.prompts,
        }
    }
}

/// Bounded CPU glyph rasterization cache paired with a reusable `swash::scale::ScaleContext`.
struct CpuGlyphCache {
    scale_ctx: ScaleContext,
    glyphs: HashMap<GlyphKey, Arc<RasterizedGlyph>>,
}

impl CpuGlyphCache {
    /// Creates an empty CPU raster cache.
    fn new() -> Self {
        Self {
            scale_ctx: ScaleContext::new(),
            glyphs: HashMap::new(),
        }
    }

    /// Fetches or rasterizes `(face, gid, size_half_px)` using `swash`.
    fn get_or_rasterize(
        &mut self,
        face: Face,
        gid: GlyphId,
        size_half_px: u16,
    ) -> Arc<RasterizedGlyph> {
        let key = GlyphKey {
            face,
            glyph_id: gid,
            size_half_px,
        };
        if let Some(entry) = self.glyphs.get(&key) {
            return Arc::clone(entry);
        }

        let font = shared_fonts().get(face);
        let size = f32::from(size_half_px) * 0.5;
        let advance = font.glyph_metrics(&[]).scale(size).advance_width(gid);

        let mut scaler = self.scale_ctx.builder(font).size(size).hint(true).build();
        let rendered = Render::new(&[Source::Outline])
            .format(Format::Alpha)
            .render(&mut scaler, gid);

        let glyph = match rendered {
            Some(img) if img.placement.width > 0 && img.placement.height > 0 => RasterizedGlyph {
                width: img.placement.width,
                height: img.placement.height,
                left: img.placement.left,
                top: img.placement.top,
                advance,
                alpha: img.data,
            },
            _ => RasterizedGlyph {
                width: 0,
                height: 0,
                left: 0,
                top: 0,
                advance,
                alpha: Vec::new(),
            },
        };

        if self.glyphs.len() >= MAX_CPU_GLYPHS {
            self.glyphs.clear();
        }
        let arc = Arc::new(glyph);
        self.glyphs.insert(key, Arc::clone(&arc));
        arc
    }
}

/// Persistent `1024x1024` `Alpha8` shelf-packed GPU glyph atlas with epoch invalidation.
struct GlyphAtlas {
    current_epoch: u64,
    initialized_epoch: Option<u64>,
    cursor_x: u32,
    cursor_y: u32,
    row_h: u32,
    uvs: HashMap<GlyphKey, AtlasGlyph>,
}

impl GlyphAtlas {
    /// Creates an uninitialized atlas starting at epoch `1`.
    fn new() -> Self {
        Self {
            current_epoch: 1,
            initialized_epoch: None,
            cursor_x: ATLAS_PADDING,
            cursor_y: ATLAS_PADDING,
            row_h: 0,
            uvs: HashMap::new(),
        }
    }

    /// Bumps the epoch so the next GPU draw cleanly re-allocates and repopulates the atlas.
    fn invalidate(&mut self) {
        self.current_epoch = self.current_epoch.saturating_add(1);
        self.initialized_epoch = None;
        self.reset_packing();
    }

    /// Resets shelf cursors and drops all cached UV placements.
    fn reset_packing(&mut self) {
        self.cursor_x = ATLAS_PADDING;
        self.cursor_y = ATLAS_PADDING;
        self.row_h = 0;
        self.uvs.clear();
    }

    /// Emits a zeroed `Full` `1024x1024` `Alpha8` texture upload when the atlas is uninitialized
    /// for the current epoch or after a full-atlas eviction reset.
    fn ensure_initialized(&mut self, uploads: &mut Vec<UiTextureUpload>) {
        if self.initialized_epoch == Some(self.current_epoch) {
            return;
        }
        self.reset_packing();
        self.initialized_epoch = Some(self.current_epoch);
        uploads.push(UiTextureUpload::Full {
            id: GLYPH_ATLAS_TEX_ID,
            width: ATLAS_SIZE,
            height: ATLAS_SIZE,
            format: UiTextureFormat::Alpha8,
            pixels: vec![0_u8; (ATLAS_SIZE as usize) * (ATLAS_SIZE as usize)],
        });
    }

    /// Looks up or packs `(face, gid, size_half_px)`, queuing a [`UiTextureUpload::SubRect`] only
    /// when the glyph was not yet resident in the GPU atlas.
    fn resolve(
        &mut self,
        face: Face,
        gid: GlyphId,
        size_half_px: u16,
        uploads: &mut Vec<UiTextureUpload>,
    ) -> AtlasGlyph {
        self.ensure_initialized(uploads);

        let key = GlyphKey {
            face,
            glyph_id: gid,
            size_half_px,
        };
        if let Some(&entry) = self.uvs.get(&key) {
            return entry;
        }

        let raster = rasterize_glyph_id(face, gid, size_half_px);
        if raster.width == 0 || raster.height == 0 {
            let empty = AtlasGlyph {
                uv: [0.0; 4],
                width: 0,
                height: 0,
                left: raster.left,
                top: raster.top,
                advance: raster.advance,
            };
            self.uvs.insert(key, empty);
            return empty;
        }

        let w = raster.width.min(ATLAS_SIZE - ATLAS_PADDING * 2);
        let h = raster.height.min(ATLAS_SIZE - ATLAS_PADDING * 2);

        if self.cursor_x + w + ATLAS_PADDING > ATLAS_SIZE {
            self.cursor_x = ATLAS_PADDING;
            self.cursor_y = self
                .cursor_y
                .saturating_add(self.row_h)
                .saturating_add(ATLAS_PADDING);
            self.row_h = 0;
        }

        if self.cursor_y + h + ATLAS_PADDING > ATLAS_SIZE {
            self.reset_packing();
            uploads.push(UiTextureUpload::Full {
                id: GLYPH_ATLAS_TEX_ID,
                width: ATLAS_SIZE,
                height: ATLAS_SIZE,
                format: UiTextureFormat::Alpha8,
                pixels: vec![0_u8; (ATLAS_SIZE as usize) * (ATLAS_SIZE as usize)],
            });
        }

        let x = self.cursor_x;
        let y = self.cursor_y;
        self.cursor_x = self
            .cursor_x
            .saturating_add(w)
            .saturating_add(ATLAS_PADDING);
        self.row_h = self.row_h.max(h);

        let pixels = if w == raster.width && h == raster.height {
            raster.alpha.clone()
        } else {
            let mut cropped = vec![0_u8; (w as usize) * (h as usize)];
            for row in 0..(h as usize) {
                let src_off = row * (raster.width as usize);
                let dst_off = row * (w as usize);
                cropped[dst_off..(dst_off + w as usize)]
                    .copy_from_slice(&raster.alpha[src_off..(src_off + w as usize)]);
            }
            cropped
        };

        uploads.push(UiTextureUpload::SubRect {
            id: GLYPH_ATLAS_TEX_ID,
            x,
            y,
            width: w,
            height: h,
            format: UiTextureFormat::Alpha8,
            pixels,
        });

        let inv = 1.0 / (ATLAS_SIZE as f32);
        let entry = AtlasGlyph {
            uv: [
                (x as f32) * inv,
                (y as f32) * inv,
                ((x + w) as f32) * inv,
                ((y + h) as f32) * inv,
            ],
            width: w,
            height: h,
            left: raster.left,
            top: raster.top,
            advance: raster.advance,
        };
        self.uvs.insert(key, entry);
        entry
    }
}

static SHARED_FONTS: OnceLock<SharedFonts> = OnceLock::new();
static CPU_CACHE: OnceLock<Mutex<CpuGlyphCache>> = OnceLock::new();
static GPU_ATLAS: OnceLock<Mutex<GlyphAtlas>> = OnceLock::new();

/// Returns the process-wide embedded [`SharedFonts`] table.
fn shared_fonts() -> &'static SharedFonts {
    SHARED_FONTS.get_or_init(SharedFonts::load)
}

/// Returns the process-wide bounded CPU glyph raster cache.
fn cpu_cache() -> &'static Mutex<CpuGlyphCache> {
    CPU_CACHE.get_or_init(|| Mutex::new(CpuGlyphCache::new()))
}

/// Returns the process-wide persistent `1024x1024` GPU glyph atlas.
fn gpu_atlas() -> &'static Mutex<GlyphAtlas> {
    GPU_ATLAS.get_or_init(|| Mutex::new(GlyphAtlas::new()))
}

/// Quantizes `size` to half-pixel increments in `[4.0, 512.0]` for crisp HiDPI cache keys.
#[inline]
fn quantize_size(size: f32) -> u16 {
    let clamped = if size.is_finite() {
        size.clamp(4.0, 512.0)
    } else {
        14.0
    };
    (clamped * 2.0).round() as u16
}

/// Maps `ch` to its glyph identifier in `face`, falling back to `Regular` when an ASCII/UI
/// character is missing from a specialized face.
fn map_glyph(face: Face, ch: char) -> (Face, GlyphId) {
    let fonts = shared_fonts();
    let gid = fonts.get(face).charmap().map(ch);
    if gid != 0 || matches!(face, Face::Icons | Face::Prompts) {
        return (face, gid);
    }
    if face != Face::Regular {
        let fallback = fonts.get(Face::Regular).charmap().map(ch);
        if fallback != 0 {
            return (Face::Regular, fallback);
        }
    }
    (face, gid)
}

/// Fetches or rasterizes `(face, gid, size_half_px)` from the process-wide bounded CPU cache.
fn rasterize_glyph_id(face: Face, gid: GlyphId, size_half_px: u16) -> Arc<RasterizedGlyph> {
    let mut guard = cpu_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    guard.get_or_rasterize(face, gid, size_half_px)
}

/// Returns the current monotonic GPU glyph atlas epoch.
pub fn atlas_epoch() -> u64 {
    let guard = gpu_atlas()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    guard.current_epoch
}

/// Invalidates the persistent GPU glyph atlas (for example after WebGL context loss/restore) so
/// the next GPU frame re-emits a `Full` allocation and incrementally re-uploads active glyphs.
pub fn invalidate_gpu_atlas() {
    let mut guard = gpu_atlas()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    guard.invalidate();
}

/// Returns scaled vertical font metrics for `face` at logical pixel `size`.
pub fn font_metrics(face: Face, size: f32) -> FontMetrics {
    let q = f32::from(quantize_size(size)) * 0.5;
    let m = shared_fonts().get(face).metrics(&[]).scale(q);
    let cap_height = if m.cap_height > 0.0 {
        m.cap_height
    } else {
        q * 0.72
    };
    let line_height = (q * 1.25).max(m.ascent + m.descent).ceil();
    FontMetrics {
        ascent: m.ascent,
        descent: m.descent,
        leading: m.leading,
        cap_height,
        line_height,
    }
}

/// Returns `true` when `face` maps `ch` to a real, non-zero glyph ID in its character map.
pub fn has_glyph(face: Face, ch: char) -> bool {
    shared_fonts().get(face).charmap().map(ch) != 0
}

/// Computes the exact horizontal advance width in logical pixels of a single line of text,
/// incorporating `swash` glyph metrics.
fn measure_line_width(face: Face, size: f32, line: &str) -> f32 {
    if line.is_empty() || size <= 0.0 {
        return 0.0;
    }
    let fonts = shared_fonts();
    let q = f32::from(quantize_size(size)) * 0.5;
    let primary_font = fonts.get(face);
    let primary_cmap = primary_font.charmap();
    let primary_gm = primary_font.glyph_metrics(&[]).scale(q);
    let fallback_font = fonts.get(Face::Regular);
    let fallback_cmap = fallback_font.charmap();
    let fallback_gm = fallback_font.glyph_metrics(&[]).scale(q);

    let mut width = 0.0_f32;
    for ch in line.chars() {
        let gid = primary_cmap.map(ch);
        if gid != 0 || matches!(face, Face::Icons | Face::Prompts) {
            width += primary_gm.advance_width(gid);
        } else {
            let fgid = fallback_cmap.map(ch);
            width += fallback_gm.advance_width(fgid);
        }
    }
    width
}

/// Measures the exact bounding box `(width, height)` in logical pixels for `text` rendered in
/// `face` at pixel `size`.
///
/// Single-line text reports its em height (`size`) so tight button and badge heights match optical
/// cap-height centering without spurious vertical clipping lints; multi-line text adds
/// `line_height` for each additional line.
pub fn measure_text(face: Face, size: f32, text: &str) -> (f32, f32) {
    if size <= 0.0 || text.is_empty() {
        return (0.0, 0.0);
    }
    let metrics = font_metrics(face, size);
    let mut max_w = 0.0_f32;
    let mut lines = 0_usize;
    for line in text.split('\n') {
        lines += 1;
        max_w = max_w.max(measure_line_width(face, size, line));
    }
    let height = if lines <= 1 {
        size
    } else {
        size + ((lines - 1) as f32) * metrics.line_height
    };
    (max_w, height)
}

/// Fits `text` into `max_width` logical pixels in `face` at `size`, cleanly appending `"..."`
/// only when `text` exceeds `max_width`.
pub fn fit_text(face: Face, size: f32, text: &str, max_width: f32) -> String {
    if text.is_empty() || size <= 0.0 || max_width <= 0.0 {
        return String::new();
    }
    if measure_line_width(face, size, text) <= max_width {
        return text.to_owned();
    }
    let ellipsis = "...";
    let ellipsis_w = measure_line_width(face, size, ellipsis);
    if ellipsis_w > max_width {
        let mut out = String::new();
        for ch in text.chars() {
            let candidate = format!("{out}{ch}");
            if measure_line_width(face, size, &candidate) > max_width {
                break;
            }
            out = candidate;
        }
        return out;
    }

    let budget = (max_width - ellipsis_w).max(0.0);
    let mut end_byte = 0_usize;
    let mut acc_w = 0.0_f32;
    let fonts = shared_fonts();
    let q = f32::from(quantize_size(size)) * 0.5;
    let primary_font = fonts.get(face);
    let primary_cmap = primary_font.charmap();
    let primary_gm = primary_font.glyph_metrics(&[]).scale(q);
    let fallback_font = fonts.get(Face::Regular);
    let fallback_cmap = fallback_font.charmap();
    let fallback_gm = fallback_font.glyph_metrics(&[]).scale(q);

    for (idx, ch) in text.char_indices() {
        let gid = primary_cmap.map(ch);
        let adv = if gid != 0 || matches!(face, Face::Icons | Face::Prompts) {
            primary_gm.advance_width(gid)
        } else {
            fallback_gm.advance_width(fallback_cmap.map(ch))
        };
        if acc_w + adv > budget {
            break;
        }
        acc_w += adv;
        end_byte = idx + ch.len_utf8();
    }

    let trimmed = text[..end_byte].trim_end();
    format!("{trimmed}{ellipsis}")
}

/// Rasterizes a single character in `face` at logical pixel `size` using the bounded CPU cache.
pub fn rasterize_char(face: Face, size: f32, ch: char) -> Arc<RasterizedGlyph> {
    let size_half_px = quantize_size(size);
    let (resolved_face, gid) = map_glyph(face, ch);
    rasterize_glyph_id(resolved_face, gid, size_half_px)
}

/// Resolves a character into the persistent `1024x1024` `Alpha8` GPU glyph atlas, appending a
/// `Full` allocation on first use or epoch change and a `SubRect` upload only for newly seen
/// glyphs.
pub fn gpu_glyph_entry(
    face: Face,
    size: f32,
    ch: char,
    uploads: &mut Vec<UiTextureUpload>,
) -> AtlasGlyph {
    let size_half_px = quantize_size(size);
    let (resolved_face, gid) = map_glyph(face, ch);
    let mut atlas = gpu_atlas()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    atlas.resolve(resolved_face, gid, size_half_px, uploads)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_six_embedded_faces_rasterize_non_empty_antialiased_glyphs() {
        let samples = [
            (Face::Regular, 'A'),
            (Face::Bold, 'W'),
            (Face::Mono, '0'),
            (Face::MonoBold, '9'),
            (Face::Icons, '\u{E26E}'),
            (Face::Prompts, '\u{21D3}'),
        ];
        for (face, ch) in samples {
            assert!(has_glyph(face, ch), "{face:?} missing sample char {ch:?}");
            let glyph = rasterize_char(face, 24.0, ch);
            assert!(glyph.width > 0 && glyph.height > 0, "{face:?} empty bitmap");
            assert_eq!(
                glyph.alpha.len(),
                (glyph.width as usize) * (glyph.height as usize)
            );
            assert!(glyph.alpha.iter().any(|&a| a > 200), "{face:?} no ink");
            assert!(
                glyph.alpha.iter().any(|&a| a > 0 && a < 255),
                "{face:?} should produce antialiased intermediate alpha values"
            );
        }
    }

    #[test]
    fn proportional_measurement_and_fit_text_behave_accurately() {
        let (narrow_w, narrow_h) = measure_text(Face::Regular, 16.0, "iiii");
        let (wide_w, wide_h) = measure_text(Face::Regular, 16.0, "WWWW");
        assert!(wide_w > narrow_w * 2.0, "proportional metrics expected");
        assert_eq!(narrow_h, 16.0);
        assert_eq!(wide_h, 16.0);

        let (mono_i, _) = measure_text(Face::Mono, 16.0, "iiii");
        let (mono_w, _) = measure_text(Face::Mono, 16.0, "WWWW");
        assert!((mono_i - mono_w).abs() < 0.05, "mono advances must match");

        let exact = fit_text(Face::Regular, 14.0, "Selkies", 200.0);
        assert_eq!(exact, "Selkies");

        let clipped = fit_text(Face::Regular, 14.0, "VeryLongStreamResolutionLabel", 68.0);
        assert!(clipped.ends_with("..."));
        assert!(measure_text(Face::Regular, 14.0, &clipped).0 <= 68.5);
    }

    #[test]
    fn gpu_atlas_uploads_full_once_then_incremental_subrects_and_resets_on_epoch() {
        let mut atlas = GlyphAtlas::new();
        let epoch_before = atlas.current_epoch;
        let (face_s, gid_s) = map_glyph(Face::Regular, 'S');
        let (face_k, gid_k) = map_glyph(Face::Bold, 'K');
        let size_key = quantize_size(16.0);

        let mut frame1_uploads = Vec::new();
        let a1 = atlas.resolve(face_s, gid_s, size_key, &mut frame1_uploads);
        assert!(a1.width > 0 && a1.height > 0);
        assert_eq!(frame1_uploads.len(), 2);
        assert!(matches!(
            frame1_uploads[0],
            UiTextureUpload::Full {
                id: GLYPH_ATLAS_TEX_ID,
                width: ATLAS_SIZE,
                height: ATLAS_SIZE,
                format: UiTextureFormat::Alpha8,
                ..
            }
        ));
        assert!(matches!(
            frame1_uploads[1],
            UiTextureUpload::SubRect {
                id: GLYPH_ATLAS_TEX_ID,
                format: UiTextureFormat::Alpha8,
                ..
            }
        ));

        // Second lookup of the exact same glyph emits zero uploads.
        let mut frame2_uploads = Vec::new();
        let a2 = atlas.resolve(face_s, gid_s, size_key, &mut frame2_uploads);
        assert_eq!(a1.uv, a2.uv);
        assert!(frame2_uploads.is_empty());

        // New glyph emits only a single SubRect upload, never another Full upload.
        let b1 = atlas.resolve(face_k, gid_k, size_key, &mut frame2_uploads);
        assert!(b1.width > 0 && b1.height > 0);
        assert_eq!(frame2_uploads.len(), 1);
        assert!(matches!(frame2_uploads[0], UiTextureUpload::SubRect { .. }));

        // Context restore epoch bump triggers a fresh Full upload on next draw.
        atlas.invalidate();
        assert!(atlas.current_epoch > epoch_before);
        let mut frame3_uploads = Vec::new();
        let _ = atlas.resolve(face_s, gid_s, size_key, &mut frame3_uploads);
        assert_eq!(frame3_uploads.len(), 2);
        assert!(matches!(frame3_uploads[0], UiTextureUpload::Full { .. }));
        assert!(matches!(frame3_uploads[1], UiTextureUpload::SubRect { .. }));
    }
}
