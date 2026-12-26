/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Text as pictures: how wide a line is, and the bitmaps it is drawn of.
//!
//! What letters look like is the host's to say ([`Type`]): a page draws them with the browser's
//! own text engine, and a native program with the fonts of its system, so that every language the
//! device can show is shown, and none of it is carried along. Where a host has nothing better,
//! [`Bundled`] draws Latin, Greek, and Cyrillic. The marks and the button prompts are the
//! interface's own fonts everywhere.
//!
//! A line is drawn in pieces ([`pieces`]): the letters of a simple script one by one, so that a
//! changing figure needs no new picture, and the words of one whose letters join or change with
//! their neighbors whole. Each piece is drawn once per size, kept, and packed into one `Alpha8`
//! atlas on the GPU, of which a frame uploads only what is new.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

use serde::{Deserialize, Serialize};
use swash::scale::{Render, ScaleContext, Source};
use swash::zeno::Format;
use swash::{Charmap, FontRef, GlyphMetrics};
use unicode_bidi::BidiInfo;

use crate::batch::{UiTextureFormat, UiTextureId, UiTextureUpload};

/// The texture of the atlas.
pub const GLYPH_ATLAS_TEX_ID: UiTextureId = 1;

/// The atlas's width and height in pixels, enough for a screen's text at three pixels to one.
pub const ATLAS_SIZE: u32 = 2048;

/// How many pieces are kept drawn, and how many widths, before the store starts anew.
const MOST_KEPT: usize = 8192;

/// The gap around a piece in the atlas, so that none shows at the edge of another.
const ATLAS_PADDING: u32 = 1;

#[cfg(not(target_family = "wasm"))]
static TEXT_FACES: [&[u8]; 4] = [
    include_bytes!("../assets/fonts/NotoSans-Regular.ttf"),
    include_bytes!("../assets/fonts/NotoSans-Bold.ttf"),
    include_bytes!("../assets/fonts/NotoSansMono-Regular.ttf"),
    include_bytes!("../assets/fonts/NotoSansMono-Bold.ttf"),
];
static FONT_ICONS: &[u8] = include_bytes!("../assets/fonts/Phosphor.ttf");
static FONT_PROMPTS: &[u8] = include_bytes!("../assets/fonts/PromptFont.ttf");

/// The faces of the interface: text in two weights, the same with letters of one width, and two
/// sets of marks.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Face {
    /// Ordinary text.
    #[default]
    Regular,
    /// Titles and what is stressed.
    Bold,
    /// Figures, addresses, and code.
    Mono,
    /// The same, stressed.
    MonoBold,
    /// The marks of [`crate::icons::ui`].
    Icons,
    /// The buttons and keys of [`crate::icons::prompt`].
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

/// Tightly cropped antialiased single-channel alpha bitmap of a piece of text, with its place and width.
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

/// Where a piece of text is in the atlas.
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

/// What letters look like on this device.
pub trait Type: Send {
    /// The heights of a face at `size` pixels.
    fn metrics(&mut self, face: Face, size: f32) -> FontMetrics;
    /// How far a piece of text of one direction moves the pen.
    fn advance(&mut self, face: Face, size: f32, text: &str, from_right: bool) -> f32;
    /// The picture of a piece of text of one direction.
    fn raster(&mut self, face: Face, size: f32, text: &str, from_right: bool) -> RasterizedGlyph;
}

/// One bundled font with its tables at hand.
#[derive(Clone, Copy)]
struct Cut {
    font: FontRef<'static>,
    letters: Charmap<'static>,
}

impl Cut {
    fn of(bytes: &'static [u8]) -> Self {
        let font = FontRef::from_index(bytes, 0).expect("a bundled font parses");
        Self {
            font,
            letters: font.charmap(),
        }
    }

    fn widths(&self, size: f32) -> GlyphMetrics<'static> {
        self.font.glyph_metrics(&[]).scale(size)
    }
}

/// The fonts the interface carries: the marks and prompts, and in a native build a Latin, Greek,
/// and Cyrillic text face for a device that has none.
pub struct Bundled {
    text: Vec<Cut>,
    marks: [Cut; 2],
    scaler: ScaleContext,
}

impl Default for Bundled {
    fn default() -> Self {
        #[cfg(not(target_family = "wasm"))]
        let text = TEXT_FACES.into_iter().map(Cut::of).collect();
        #[cfg(target_family = "wasm")]
        let text = Vec::new();
        Self {
            text,
            marks: [Cut::of(FONT_ICONS), Cut::of(FONT_PROMPTS)],
            scaler: ScaleContext::new(),
        }
    }
}

impl Bundled {
    /// The font that has `c`, the face's own or the ordinary one, else the face's own.
    fn cut(&self, face: Face, c: char) -> Option<Cut> {
        let own = match face {
            Face::Icons => return Some(self.marks[0]),
            Face::Prompts => return Some(self.marks[1]),
            Face::Regular => self.text.first(),
            Face::Bold => self.text.get(1),
            Face::Mono => self.text.get(2),
            Face::MonoBold => self.text.get(3),
        }?;
        let ordinary = self.text.first().filter(|cut| cut.letters.map(c) != 0);
        Some(if own.letters.map(c) == 0 {
            *ordinary.unwrap_or(own)
        } else {
            *own
        })
    }

    /// Whether a face has a character.
    pub fn has(&self, face: Face, c: char) -> bool {
        self.cut(face, c).is_some_and(|cut| cut.letters.map(c) != 0)
    }
}

impl Type for Bundled {
    fn metrics(&mut self, face: Face, size: f32) -> FontMetrics {
        let Some(cut) = self.cut(face, 'x') else {
            return FontMetrics {
                ascent: size,
                descent: size * 0.25,
                leading: 0.0,
                cap_height: size * 0.72,
                line_height: (size * 1.25).ceil(),
            };
        };
        let m = cut.font.metrics(&[]).scale(size);
        FontMetrics {
            ascent: m.ascent,
            descent: m.descent,
            leading: m.leading,
            cap_height: if m.cap_height > 0.0 {
                m.cap_height
            } else {
                size * 0.72
            },
            line_height: (size * 1.25).max(m.ascent + m.descent).ceil(),
        }
    }

    fn advance(&mut self, face: Face, size: f32, text: &str, _from_right: bool) -> f32 {
        let wide = |c: char| {
            self.cut(face, c).map_or(0.0, |cut| {
                cut.widths(size).advance_width(cut.letters.map(c))
            })
        };
        text.chars().map(wide).sum()
    }

    fn raster(&mut self, face: Face, size: f32, text: &str, from_right: bool) -> RasterizedGlyph {
        let mut drawn = Vec::new();
        let mut pen = 0.0;
        let letters: Vec<char> = if from_right {
            text.chars().rev().collect()
        } else {
            text.chars().collect()
        };
        for c in letters {
            let Some(cut) = self.cut(face, c) else {
                continue;
            };
            let id = cut.letters.map(c);
            let mut scaler = self.scaler.builder(cut.font).size(size).hint(true).build();
            if let Some(image) = Render::new(&[Source::Outline])
                .format(Format::Alpha)
                .render(&mut scaler, id)
            {
                let at = image.placement;
                drawn.push((
                    at.left + pen as i32,
                    at.top,
                    at.width,
                    at.height,
                    image.data,
                ));
            }
            pen += cut.widths(size).advance_width(id);
        }
        together(pen, &drawn)
    }
}

/// One bitmap of several, each with its left, its top above the baseline, its width, and its
/// height, for a pen that moves by `advance`.
pub fn together(advance: f32, drawn: &[(i32, i32, u32, u32, Vec<u8>)]) -> RasterizedGlyph {
    let seen = || drawn.iter().filter(|(_, _, w, h, _)| *w > 0 && *h > 0);
    let left = seen().map(|d| d.0).min().unwrap_or(0);
    let top = seen().map(|d| d.1).max().unwrap_or(0);
    let right = seen().map(|d| d.0 + d.2 as i32).max().unwrap_or(0);
    let foot = seen().map(|d| d.1 - d.3 as i32).min().unwrap_or(0);
    let (width, height) = ((right - left).max(0) as u32, (top - foot).max(0) as u32);
    let mut alpha = vec![0; width as usize * height as usize];
    for (x, y, w, _, pixels) in seen() {
        for (row, line) in pixels.chunks_exact(*w as usize).enumerate() {
            let from = ((top - y) as usize + row) * width as usize + (x - left) as usize;
            for (to, from) in alpha[from..from + line.len()].iter_mut().zip(line) {
                *to = (*to).max(*from);
            }
        }
    }
    RasterizedGlyph {
        width,
        height,
        left,
        top,
        advance,
        alpha,
    }
}

/// A part of a line that is drawn as one picture.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Piece<'a> {
    /// Its text, in the order it is read.
    pub text: Cow<'a, str>,
    /// Whether it is written from the right.
    pub from_right: bool,
}

/// Whether a letter looks the same whatever stands beside it, and is not a mark on its neighbor.
const fn stands_alone(c: char) -> bool {
    matches!(c,
        '\u{0}'..='\u{2ff}' | '\u{370}'..='\u{482}' | '\u{48a}'..='\u{58f}' | '\u{1e00}'..='\u{200a}'
        | '\u{2010}'..='\u{2027}' | '\u{202f}'..='\u{205f}' | '\u{2070}'..='\u{20cf}' | '\u{2100}'..='\u{25ff}'
        | '\u{2c00}'..='\u{2dff}' | '\u{2e00}'..='\u{3029}' | '\u{3030}'..='\u{3098}' | '\u{309b}'..='\u{a4cf}'
        | '\u{ac00}'..='\u{d7a3}' | '\u{e000}'..='\u{fb06}' | '\u{ff00}'..='\u{ffef}' | '\u{20000}'..='\u{3ffff}')
}

/// The words of a run of one direction, a space being a word of its own.
fn words(run: &str) -> impl DoubleEndedIterator<Item = &str> {
    run.split_inclusive(' ').flat_map(|part| {
        let word = part.trim_end_matches(' ');
        [word, &part[word.len()..]]
            .into_iter()
            .filter(|piece| !piece.is_empty())
    })
}

/// Whether a line without a direction of its own is written from the right.
static BASE_FROM_RIGHT: AtomicBool = AtomicBool::new(false);

/// Says which way the interface's language is written, which orders lines of both directions.
pub fn set_base_direction(from_right: bool) {
    BASE_FROM_RIGHT.store(from_right, Ordering::Relaxed);
}

/// The pieces of a line from left to right as they are seen.
pub fn pieces(line: &str) -> Vec<Piece<'_>> {
    if line.chars().all(stands_alone) {
        let one = |(at, c): (usize, char)| Piece {
            text: Cow::Borrowed(&line[at..at + c.len_utf8()]),
            from_right: false,
        };
        return line.char_indices().map(one).collect();
    }
    let base = if BASE_FROM_RIGHT.load(Ordering::Relaxed) {
        unicode_bidi::RTL_LEVEL
    } else {
        unicode_bidi::LTR_LEVEL
    };
    let bidi = BidiInfo::new(line, Some(base));
    let mut out = Vec::new();
    for paragraph in &bidi.paragraphs {
        let (levels, runs) = bidi.visual_runs(paragraph, paragraph.range.clone());
        for run in runs {
            let from_right = levels[run.start].is_rtl();
            let piece = |text| Piece {
                text: Cow::Borrowed(text),
                from_right,
            };
            if from_right {
                out.extend(words(&line[run]).rev().map(piece));
            } else {
                out.extend(words(&line[run]).map(piece));
            }
        }
    }
    out
}

/// What a kept piece is known by: its face, its size in half pixels, its direction, and its text.
type PieceKey = (Face, u16, bool, String);

/// The letters of the device and what was drawn of them.
struct Store {
    host: Option<Box<dyn Type>>,
    bundled: Bundled,
    drawn: HashMap<PieceKey, Arc<RasterizedGlyph>>,
    widths: HashMap<PieceKey, f32>,
    heights: HashMap<(Face, u16), FontMetrics>,
}

impl Store {
    fn of(&mut self, face: Face) -> &mut dyn Type {
        match &mut self.host {
            Some(host) if !matches!(face, Face::Icons | Face::Prompts) => host.as_mut(),
            _ => &mut self.bundled,
        }
    }

    fn drawn(&mut self, key: &PieceKey) -> Arc<RasterizedGlyph> {
        if let Some(held) = self.drawn.get(key) {
            return Arc::clone(held);
        }
        let glyph = Arc::new(self.of(key.0).raster(key.0, pixels(key.1), &key.3, key.2));
        if self.drawn.len() >= MOST_KEPT {
            self.drawn.clear();
        }
        self.drawn.insert(key.clone(), Arc::clone(&glyph));
        glyph
    }

    fn width(&mut self, key: PieceKey) -> f32 {
        if let Some(held) = self.widths.get(&key) {
            return *held;
        }
        let wide = self.of(key.0).advance(key.0, pixels(key.1), &key.3, key.2);
        if self.widths.len() >= MOST_KEPT {
            self.widths.clear();
        }
        self.widths.insert(key, wide);
        wide
    }
}

/// Persistent `Alpha8` shelf-packed GPU glyph atlas with epoch invalidation.
struct GlyphAtlas {
    current_epoch: u64,
    initialized_epoch: Option<u64>,
    cursor_x: u32,
    cursor_y: u32,
    row_h: u32,
    uvs: HashMap<PieceKey, AtlasGlyph>,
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

    /// Emits a zeroed `Full` `Alpha8` texture upload when the atlas is uninitialized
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

    /// Packs a piece that is not in the atlas yet, queuing its [`UiTextureUpload::SubRect`].
    fn resolve(
        &mut self,
        key: PieceKey,
        raster: &RasterizedGlyph,
        uploads: &mut Vec<UiTextureUpload>,
    ) -> AtlasGlyph {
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

static STORE: OnceLock<Mutex<Store>> = OnceLock::new();
static GPU_ATLAS: OnceLock<Mutex<GlyphAtlas>> = OnceLock::new();

fn store() -> MutexGuard<'static, Store> {
    let new = || Store {
        host: None,
        bundled: Bundled::default(),
        drawn: HashMap::new(),
        widths: HashMap::new(),
        heights: HashMap::new(),
    };
    STORE
        .get_or_init(|| Mutex::new(new()))
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

fn gpu_atlas() -> MutexGuard<'static, GlyphAtlas> {
    GPU_ATLAS
        .get_or_init(|| Mutex::new(GlyphAtlas::new()))
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

/// Has text drawn with the device's own letters.
pub fn set_type(host: Box<dyn Type>) {
    store().host = Some(host);
    letters_changed();
}

/// Forgets every picture and width, as when a font has arrived that was not there before.
pub fn letters_changed() {
    let mut held = store();
    held.drawn.clear();
    held.widths.clear();
    held.heights.clear();
    drop(held);
    invalidate_gpu_atlas();
}

/// A size in half pixels, from 4 to 512.
fn half_pixels(size: f32) -> u16 {
    let size = if size.is_finite() {
        size.clamp(4.0, 512.0)
    } else {
        14.0
    };
    (size * 2.0).round() as u16
}

fn pixels(half: u16) -> f32 {
    f32::from(half) * 0.5
}

/// The current epoch of the atlas.
pub fn atlas_epoch() -> u64 {
    gpu_atlas().current_epoch
}

/// Has the next frame allocate the atlas and fill it again, as after the GPU's context was lost.
pub fn invalidate_gpu_atlas() {
    gpu_atlas().invalidate();
}

/// The heights of a face at a size.
pub fn font_metrics(face: Face, size: f32) -> FontMetrics {
    let key = (face, half_pixels(size));
    let mut held = store();
    if let Some(known) = held.heights.get(&key) {
        return *known;
    }
    let metrics = held.of(face).metrics(face, pixels(key.1));
    held.heights.insert(key, metrics);
    metrics
}

/// Whether one of the interface's own fonts has a character.
pub fn has_glyph(face: Face, c: char) -> bool {
    store().bundled.has(face, c)
}

/// How wide a line is.
fn line_width(face: Face, size: f32, line: &str) -> f32 {
    let half = half_pixels(size);
    let mut held = store();
    pieces(line)
        .into_iter()
        .map(|p| held.width((face, half, p.from_right, p.text.into_owned())))
        .sum()
}

/// The width and height of a text in logical pixels. One line is as high as its letters' size, so
/// that a name stands in the middle of its button, and each further one adds a line's height.
pub fn measure_text(face: Face, size: f32, text: &str) -> (f32, f32) {
    if size <= 0.0 || text.is_empty() {
        return (0.0, 0.0);
    }
    let wide = text
        .split('\n')
        .map(|line| line_width(face, size, line))
        .fold(0.0, f32::max);
    let more = text.matches('\n').count() as f32;
    let step = if more > 0.0 {
        font_metrics(face, size).line_height
    } else {
        0.0
    };
    (wide, size + more * step)
}

/// `text`, or as much of it as fits into `max_width` with an ellipsis after it.
pub fn fit_text(face: Face, size: f32, text: &str, max_width: f32) -> String {
    if text.is_empty() || size <= 0.0 || max_width <= 0.0 {
        return String::new();
    }
    if line_width(face, size, text) <= max_width {
        return text.to_owned();
    }
    let ends: Vec<usize> = text.char_indices().map(|(at, _)| at).collect();
    let cut = |count: usize| format!("{}\u{2026}", text[..ends[count]].trim_end());
    let fitting = ends.len().min(1 + (max_width / (size * 0.1)) as usize);
    let (mut fits, mut over) = (0, fitting);
    while fits + 1 < over {
        let middle = usize::midpoint(fits, over);
        if line_width(face, size, &cut(middle)) <= max_width {
            fits = middle
        } else {
            over = middle
        }
    }
    if fits == 0 { String::new() } else { cut(fits) }
}

/// The picture of a piece of text.
pub fn rasterize(face: Face, size: f32, piece: &Piece<'_>) -> Arc<RasterizedGlyph> {
    store().drawn(&(
        face,
        half_pixels(size),
        piece.from_right,
        piece.text.clone().into_owned(),
    ))
}

/// Where a piece of text is in the atlas, putting it there first where it is not.
pub fn gpu_glyph_entry(
    face: Face,
    size: f32,
    piece: &Piece<'_>,
    uploads: &mut Vec<UiTextureUpload>,
) -> AtlasGlyph {
    let key = (
        face,
        half_pixels(size),
        piece.from_right,
        piece.text.clone().into_owned(),
    );
    let mut atlas = gpu_atlas();
    atlas.ensure_initialized(uploads);
    if let Some(held) = atlas.uvs.get(&key) {
        return *held;
    }
    let raster = store().drawn(&key);
    atlas.resolve(key, &raster, uploads)
}

/// The one glyph of a mark or a prompt.
pub fn mark(glyph: &str) -> Piece<'_> {
    Piece {
        text: Cow::Borrowed(glyph),
        from_right: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seen(line: &str) -> Vec<String> {
        pieces(line)
            .into_iter()
            .map(|piece| piece.text.into_owned())
            .collect()
    }

    #[test]
    fn every_bundled_face_draws_its_letters() {
        let samples = [
            (Face::Regular, "A"),
            (Face::Bold, "W"),
            (Face::Mono, "0"),
            (Face::MonoBold, "9"),
            (Face::Icons, "\u{E26E}"),
            (Face::Prompts, "\u{21D3}"),
        ];
        for (face, letter) in samples {
            let glyph = rasterize(face, 24.0, &mark(letter));
            assert!(glyph.width > 0 && glyph.height > 0, "{face:?}");
            assert_eq!(
                glyph.alpha.len(),
                glyph.width as usize * glyph.height as usize
            );
        }
        assert!(!has_glyph(Face::Icons, '\u{10ffff}'));
    }

    #[test]
    fn letters_that_stand_alone_are_drawn_alone_and_those_that_join_as_words() {
        assert_eq!(seen("60 fps"), ["6", "0", " ", "f", "p", "s"]);
        assert_eq!(seen("설정"), ["설", "정"]);
        assert_eq!(seen("वीडियो दर"), ["वीडियो", " ", "दर"]);
        assert_eq!(seen("n\u{303}a b"), ["n\u{303}a", " ", "b"]);
    }

    #[test]
    fn a_line_from_the_right_is_ordered_as_it_is_seen() {
        assert_eq!(seen("معدل البت"), ["البت", " ", "معدل"]);
        // A number belongs to the words before it, and keeps the order of its own figures.
        assert_eq!(seen("بت 60 fps"), ["60", " ", "بت", " ", "fps"]);
    }

    #[test]
    fn a_text_that_does_not_fit_ends_in_an_ellipsis_within_its_room() {
        let (whole, _) = measure_text(Face::Regular, 14.0, "Unified Selkies interface");
        let cut = fit_text(
            Face::Regular,
            14.0,
            "Unified Selkies interface",
            whole * 0.5,
        );
        assert!(cut.ends_with('\u{2026}') && cut.starts_with("Uni"), "{cut}");
        assert!(measure_text(Face::Regular, 14.0, &cut).0 <= whole * 0.5);
        assert_eq!(fit_text(Face::Regular, 14.0, "Unified", whole), "Unified");
        assert_eq!(fit_text(Face::Regular, 14.0, "Unified", 1.0), "");
    }

    #[test]
    fn the_atlas_takes_a_piece_once_and_anew_after_it_was_lost() {
        let mut uploads = Vec::new();
        let piece = mark("\u{e3}");
        invalidate_gpu_atlas();
        let first = gpu_glyph_entry(Face::Bold, 31.0, &piece, &mut uploads);
        assert!(
            first.width > 0
                && uploads
                    .iter()
                    .any(|u| matches!(u, UiTextureUpload::Full { .. }))
        );
    }
}
