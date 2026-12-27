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
//! [`crate::bundled`] draws Latin, Greek, and Cyrillic. The marks and the button prompts are the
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
use unicode_bidi::BidiInfo;

use crate::batch::{UiTextureFormat, UiTextureId, UiTextureUpload};

/// The texture of the atlas.
pub const GLYPH_ATLAS_TEX_ID: UiTextureId = 1;

/// The texture of the atlas of what has colors of its own, which there is once something has.
pub const COLOR_ATLAS_TEX_ID: UiTextureId = 2;

/// The height of that one in pixels; it is as wide as the other.
const COLOR_ATLAS_HEIGHT: u32 = 512;

/// The atlas's width and height in pixels, enough for a screen's text at three pixels to one.
pub const ATLAS_SIZE: u32 = 2048;

/// How many pieces are kept drawn, and how many widths, before the store starts anew.
const MOST_KEPT: usize = 8192;

/// How many bytes the kept pieces take at most, several times what a screen's text does: words of a
/// script whose letters join are kept whole, and whoever writes them decides how many there are.
const MOST_BYTES: usize = 32 * 1024 * 1024;

/// The gap around a piece in the atlas, so that none shows at the edge of another.
const ATLAS_PADDING: u32 = 1;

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
    /// What is drawn over that in colors of its own, as emoji are: straight RGBA of the same size.
    pub color: Option<Vec<u8>>,
}

/// One bitmap of a piece of text.
#[derive(Clone, Debug, PartialEq)]
pub struct Drawn {
    /// Its left edge from the pen.
    pub left: i32,
    /// Its top edge above the baseline.
    pub top: i32,
    /// Its width in pixels.
    pub width: u32,
    /// Its height in pixels.
    pub height: u32,
    /// Its pixels.
    pub ink: Ink,
}

/// What a bitmap is drawn with.
#[derive(Clone, Debug, PartialEq)]
pub enum Ink {
    /// The color of the text, by how much of each pixel it covers.
    Text(Vec<u8>),
    /// Colors of its own, as straight RGBA.
    Own(Vec<u8>),
}

/// Where a piece of text is in the atlas.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AtlasGlyph {
    /// Normalized atlas coordinates `[u0, v0, u1, v1]`.
    pub uv: [f32; 4],
    /// The same in the atlas of colors ([`COLOR_ATLAS_TEX_ID`]), where it has some of its own.
    pub color: Option<[f32; 4]>,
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

/// What letters and marks look like on this device.
pub trait Type: Send {
    /// The heights of a face at `size` pixels.
    fn metrics(&mut self, face: Face, size: f32) -> FontMetrics;
    /// How far a piece of text of one direction moves the pen.
    fn advance(&mut self, face: Face, size: f32, text: &str, from_right: bool) -> f32;
    /// The picture of a piece of text of one direction.
    fn raster(&mut self, face: Face, size: f32, text: &str, from_right: bool) -> RasterizedGlyph;
}

/// One bitmap of several, for a pen that moves by `advance`.
pub fn together(advance: f32, drawn: &[Drawn]) -> RasterizedGlyph {
    let whole = |one: &&Drawn| {
        let count = one.width as usize * one.height as usize;
        let has = match &one.ink {
            Ink::Text(alpha) => alpha.len(),
            Ink::Own(color) => color.len() / 4,
        };
        count > 0 && has == count
    };
    let seen = || drawn.iter().filter(whole);
    let left = seen().map(|d| d.left).min().unwrap_or(0);
    let top = seen().map(|d| d.top).max().unwrap_or(0);
    let right = seen().map(|d| d.left + d.width as i32).max().unwrap_or(0);
    let foot = seen().map(|d| d.top - d.height as i32).min().unwrap_or(0);
    let (width, height) = ((right - left).max(0) as u32, (top - foot).max(0) as u32);
    let count = width as usize * height as usize;
    let (mut alpha, mut color) = (vec![0; count], None);
    for one in seen() {
        let across = one.width as usize;
        let from = |row: usize| {
            ((top - one.top) as usize + row) * width as usize + (one.left - left) as usize
        };
        match &one.ink {
            Ink::Text(pixels) => {
                for (row, line) in pixels.chunks_exact(across).enumerate() {
                    let from = from(row);
                    for (to, pixel) in alpha[from..from + across].iter_mut().zip(line) {
                        *to = (*to).max(*pixel);
                    }
                }
            }
            Ink::Own(pixels) => {
                let color = color.get_or_insert_with(|| vec![0; count * 4]);
                for (row, line) in pixels.chunks_exact(across * 4).enumerate() {
                    let from = from(row) * 4;
                    let into = &mut color[from..from + across * 4];
                    let into = into.as_chunks_mut::<4>().0.iter_mut();
                    let pairs = into.zip(line.as_chunks::<4>().0);
                    // What stands beside it may overlap it by a clear edge.
                    for (to, pixel) in pairs.filter(|(to, pixel)| pixel[3] > to[3]) {
                        *to = *pixel;
                    }
                }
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
        color,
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

/// Whether a text begins with a letter that is written from the right.
pub fn reads_from_right(text: &str) -> bool {
    use unicode_bidi::BidiClass::{AL, L, R};
    let mut classes = text.chars().map(unicode_bidi::bidi_class);
    classes
        .find(|class| matches!(class, AL | L | R))
        .is_some_and(|class| class != L)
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
    letters: Box<dyn Type>,
    drawn: HashMap<PieceKey, Arc<RasterizedGlyph>>,
    /// The bytes of those.
    bytes: usize,
    widths: HashMap<PieceKey, f32>,
    heights: HashMap<(Face, u16), FontMetrics>,
}

impl Store {
    fn drawn(&mut self, key: &PieceKey) -> Arc<RasterizedGlyph> {
        if let Some(held) = self.drawn.get(key) {
            return Arc::clone(held);
        }
        let glyph = Arc::new(self.letters.raster(key.0, pixels(key.1), &key.3, key.2));
        let bytes = glyph.alpha.len() + glyph.color.as_ref().map_or(0, Vec::len);
        if self.drawn.len() >= MOST_KEPT || self.bytes + bytes > MOST_BYTES {
            self.drawn.clear();
            self.bytes = 0;
        }
        self.bytes += bytes;
        self.drawn.insert(key.clone(), Arc::clone(&glyph));
        glyph
    }

    fn width(&mut self, key: PieceKey) -> f32 {
        if let Some(held) = self.widths.get(&key) {
            return *held;
        }
        let wide = self.letters.advance(key.0, pixels(key.1), &key.3, key.2);
        if self.widths.len() >= MOST_KEPT {
            self.widths.clear();
        }
        self.widths.insert(key, wide);
        wide
    }
}

/// A texture that bitmaps are laid into in rows, from the top.
struct Shelves {
    id: UiTextureId,
    height: u32,
    format: UiTextureFormat,
    cursor_x: u32,
    cursor_y: u32,
    row_h: u32,
}

impl Shelves {
    const fn new(id: UiTextureId, height: u32, format: UiTextureFormat) -> Self {
        Self {
            id,
            height,
            format,
            cursor_x: ATLAS_PADDING,
            cursor_y: ATLAS_PADDING,
            row_h: 0,
        }
    }

    const fn bytes(&self) -> usize {
        match self.format {
            UiTextureFormat::Alpha8 => 1,
            UiTextureFormat::Rgba8 => 4,
        }
    }

    /// Begins at the top again, of an empty texture.
    fn clear(&mut self, uploads: &mut Vec<UiTextureUpload>) {
        self.restart();
        uploads.push(UiTextureUpload::Full {
            id: self.id,
            width: ATLAS_SIZE,
            height: self.height,
            format: self.format,
            pixels: vec![0; ATLAS_SIZE as usize * self.height as usize * self.bytes()],
        });
    }

    const fn restart(&mut self) {
        self.cursor_x = ATLAS_PADDING;
        self.cursor_y = ATLAS_PADDING;
        self.row_h = 0;
    }

    /// Whether a bitmap of this size has no room left below the others.
    const fn is_full(&self, w: u32, h: u32) -> bool {
        let below = self.cursor_x + w + ATLAS_PADDING > ATLAS_SIZE;
        let y = if below {
            self.cursor_y + self.row_h + ATLAS_PADDING
        } else {
            self.cursor_y
        };
        y + h + ATLAS_PADDING > self.height
    }

    /// Lays a bitmap down that has room, and returns where in the texture it is.
    fn lay(
        &mut self,
        [w, h]: [u32; 2],
        pixels: Vec<u8>,
        uploads: &mut Vec<UiTextureUpload>,
    ) -> [f32; 4] {
        if self.cursor_x + w + ATLAS_PADDING > ATLAS_SIZE {
            self.cursor_x = ATLAS_PADDING;
            self.cursor_y += self.row_h + ATLAS_PADDING;
            self.row_h = 0;
        }
        let (x, y) = (self.cursor_x, self.cursor_y);
        self.cursor_x += w + ATLAS_PADDING;
        self.row_h = self.row_h.max(h);
        uploads.push(UiTextureUpload::SubRect {
            id: self.id,
            x,
            y,
            width: w,
            height: h,
            format: self.format,
            pixels,
        });
        let (across, down) = (1.0 / ATLAS_SIZE as f32, 1.0 / self.height as f32);
        [
            x as f32 * across,
            y as f32 * down,
            (x + w) as f32 * across,
            (y + h) as f32 * down,
        ]
    }
}

/// The first `w` by `h` pixels of a bitmap that is `across` wide, of `bytes` each.
fn cut_to(pixels: &[u8], across: u32, [w, h]: [u32; 2], bytes: usize) -> Vec<u8> {
    let rows = pixels.chunks_exact(across as usize * bytes);
    let rows = rows.take(h as usize);
    rows.flat_map(|row| &row[..w as usize * bytes])
        .copied()
        .collect()
}

/// What was drawn of the device's letters on the graphics card, until that forgets it.
struct GlyphAtlas {
    current_epoch: u64,
    initialized_epoch: Option<u64>,
    letters: Shelves,
    /// Those with colors of their own, and whether the graphics card has their texture.
    colors: Shelves,
    has_colors: bool,
    uvs: HashMap<PieceKey, AtlasGlyph>,
}

impl GlyphAtlas {
    /// Creates an uninitialized atlas starting at epoch `1`.
    fn new() -> Self {
        let (alpha, color) = (UiTextureFormat::Alpha8, UiTextureFormat::Rgba8);
        Self {
            current_epoch: 1,
            initialized_epoch: None,
            letters: Shelves::new(GLYPH_ATLAS_TEX_ID, ATLAS_SIZE, alpha),
            colors: Shelves::new(COLOR_ATLAS_TEX_ID, COLOR_ATLAS_HEIGHT, color),
            has_colors: false,
            uvs: HashMap::new(),
        }
    }

    /// Bumps the epoch so the next GPU draw cleanly re-allocates and repopulates the atlas.
    fn invalidate(&mut self) {
        self.current_epoch = self.current_epoch.saturating_add(1);
        self.initialized_epoch = None;
        self.uvs.clear();
    }

    /// Begins the atlas anew where the graphics card has none, or not this one.
    fn ensure_initialized(&mut self, uploads: &mut Vec<UiTextureUpload>) {
        if self.initialized_epoch != Some(self.current_epoch) {
            self.initialized_epoch = Some(self.current_epoch);
            self.has_colors = false;
            self.begin(uploads);
        }
    }

    /// Forgets every place, as the letters begin at the top again.
    fn begin(&mut self, uploads: &mut Vec<UiTextureUpload>) {
        self.uvs.clear();
        self.letters.clear(uploads);
        if self.has_colors {
            self.colors.clear(uploads);
        }
    }

    /// Packs a piece that is not in the atlas yet, queuing its [`UiTextureUpload::SubRect`].
    fn resolve(
        &mut self,
        key: PieceKey,
        raster: &RasterizedGlyph,
        uploads: &mut Vec<UiTextureUpload>,
    ) -> AtlasGlyph {
        let most = |side: u32| side - ATLAS_PADDING * 2;
        let colored = raster.color.as_ref();
        let down = if colored.is_some() {
            COLOR_ATLAS_HEIGHT
        } else {
            ATLAS_SIZE
        };
        let size = [
            raster.width.min(most(ATLAS_SIZE)),
            raster.height.min(most(down)),
        ];
        let mut entry = AtlasGlyph {
            uv: [0.0; 4],
            color: None,
            width: size[0],
            height: size[1],
            left: raster.left,
            top: raster.top,
            advance: raster.advance,
        };
        if size[0] > 0 && size[1] > 0 {
            if colored.is_some() && !self.has_colors {
                self.has_colors = true;
                self.colors.clear(uploads);
            }
            let [w, h] = size;
            if self.letters.is_full(w, h) || (colored.is_some() && self.colors.is_full(w, h)) {
                self.begin(uploads);
            }
            let across = raster.width;
            let alpha = cut_to(&raster.alpha, across, size, 1);
            entry.uv = self.letters.lay(size, alpha, uploads);
            entry.color = colored.map(|color| {
                let color = cut_to(color, across, size, 4);
                self.colors.lay(size, color, uploads)
            });
        }
        self.uvs.insert(key, entry);
        entry
    }
}

/// What draws letters until a host says otherwise.
#[cfg(not(target_family = "wasm"))]
fn letters() -> Box<dyn Type> {
    Box::new(crate::bundled::Bundled::default())
}

/// In a page nothing does until the page itself is there.
#[cfg(target_family = "wasm")]
fn letters() -> Box<dyn Type> {
    Box::new(Blank)
}

/// Draws nothing.
#[cfg(target_family = "wasm")]
struct Blank;

#[cfg(target_family = "wasm")]
impl Type for Blank {
    fn metrics(&mut self, _: Face, size: f32) -> FontMetrics {
        FontMetrics {
            ascent: size,
            descent: 0.0,
            leading: 0.0,
            cap_height: size,
            line_height: size,
        }
    }

    fn advance(&mut self, _: Face, _: f32, _: &str, _: bool) -> f32 {
        0.0
    }

    fn raster(&mut self, _: Face, _: f32, _: &str, _: bool) -> RasterizedGlyph {
        together(0.0, &[])
    }
}

static STORE: OnceLock<Mutex<Store>> = OnceLock::new();
static GPU_ATLAS: OnceLock<Mutex<GlyphAtlas>> = OnceLock::new();

fn store() -> MutexGuard<'static, Store> {
    let new = || Store {
        letters: letters(),
        drawn: HashMap::new(),
        bytes: 0,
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
    store().letters = host;
    letters_changed();
}

/// Forgets every picture and width, as when a font has arrived that was not there before.
pub fn letters_changed() {
    let mut held = store();
    held.drawn.clear();
    held.bytes = 0;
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
    let metrics = held.letters.metrics(face, pixels(key.1));
    held.heights.insert(key, metrics);
    metrics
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

/// How many bytes of `text` fit into `max_width`, one character at least.
pub(crate) fn fitting(face: Face, size: f32, text: &str, max_width: f32) -> usize {
    let mut ends = Vec::new();
    let mut at = 0;
    while at < text.len() {
        at = crate::field::after(text, at);
        ends.push(at);
    }
    let fits = |end: &usize| line_width(face, size, &text[..*end]) <= max_width;
    let count = ends.partition_point(fits).max(1);
    ends.get(count - 1).copied().unwrap_or(0)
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
    fn the_pieces_that_are_kept_have_an_end_in_bytes() {
        /// Draws each piece as large as a long word is on a phone.
        struct Large;

        impl Type for Large {
            fn metrics(&mut self, _: Face, _: f32) -> FontMetrics {
                unreachable!("nothing is measured")
            }

            fn advance(&mut self, _: Face, _: f32, _: &str, _: bool) -> f32 {
                0.0
            }

            fn raster(&mut self, _: Face, _: f32, _: &str, _: bool) -> RasterizedGlyph {
                let ink = Ink::Text(vec![1; 1024 * 64]);
                let drawn = Drawn {
                    left: 0,
                    top: 0,
                    width: 1024,
                    height: 64,
                    ink,
                };
                together(0.0, &[drawn])
            }
        }

        let mut store = Store {
            letters: Box::new(Large),
            drawn: HashMap::new(),
            bytes: 0,
            widths: HashMap::new(),
            heights: HashMap::new(),
        };
        for n in 0..2_000 {
            store.drawn(&(Face::Regular, 28, true, n.to_string()));
            let held: usize = store.drawn.values().map(|one| one.alpha.len()).sum();
            assert!(held == store.bytes && held <= MOST_BYTES, "{held}");
        }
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
        let piece = mark("\u{e3}");
        // Another test that draws meanwhile may be the one that is given the whole atlas.
        let anew = (0..20).any(|_| {
            let mut uploads = Vec::new();
            invalidate_gpu_atlas();
            let first = gpu_glyph_entry(Face::Bold, 31.0, &piece, &mut uploads);
            assert!(first.width > 0);
            let mut uploads = uploads.iter();
            uploads.any(|upload| matches!(upload, UiTextureUpload::Full { .. }))
        });
        assert!(anew);
    }

    /// A text of one gray and one red pixel, beside each other.
    fn mixed() -> RasterizedGlyph {
        let one = |left, ink| Drawn {
            left,
            top: 1,
            width: 1,
            height: 1,
            ink,
        };
        together(
            2.0,
            &[
                one(0, Ink::Text(vec![128])),
                one(1, Ink::Own(vec![255, 0, 0, 200])),
                one(9, Ink::Own(vec![1, 2, 3])),
            ],
        )
    }

    #[test]
    fn what_has_colors_of_its_own_is_kept_apart_from_what_takes_the_texts() {
        let glyph = mixed();
        assert_eq!(
            (glyph.width, glyph.height),
            (2, 1),
            "one was no whole bitmap"
        );
        assert_eq!(glyph.alpha, [128, 0]);
        assert_eq!(glyph.color, Some(vec![0, 0, 0, 0, 255, 0, 0, 200]));
        assert_eq!(together(1.0, &[]).color, None);
    }

    #[test]
    fn the_atlas_of_colors_is_there_once_one_needs_it_and_begins_anew_when_full() {
        let mut atlas = GlyphAtlas::new();
        let key = |nth: u32| (Face::Regular, 28, false, nth.to_string());
        let whole = |uploads: &[UiTextureUpload], of| {
            let full =
                |up: &&UiTextureUpload| matches!(up, UiTextureUpload::Full { id, .. } if *id == of);
            uploads.iter().filter(full).count()
        };
        let mut uploads = Vec::new();
        atlas.ensure_initialized(&mut uploads);
        let letter = RasterizedGlyph {
            color: None,
            ..mixed()
        };
        assert_eq!(atlas.resolve(key(0), &letter, &mut uploads).color, None);
        assert_eq!(whole(&uploads, COLOR_ATLAS_TEX_ID), 0);

        let side = 100_u32;
        let count = (side * side) as usize;
        let emoji = RasterizedGlyph {
            width: side,
            height: side,
            alpha: vec![0; count],
            color: Some(vec![7; count * 4]),
            ..mixed()
        };
        let mut drawn = 0;
        while whole(&uploads, COLOR_ATLAS_TEX_ID) < 2 {
            drawn += 1;
            let [left, top, right, foot] = atlas
                .resolve(key(drawn), &emoji, &mut uploads)
                .color
                .expect("colors");
            assert!(left > 0.0 && top > 0.0 && right < 1.0 && foot < 1.0);
        }
        // Twenty in a row and five rows, and all the places before are forgotten.
        assert_eq!((drawn, atlas.uvs.len()), (101, 1));
        assert_eq!(whole(&uploads, GLYPH_ATLAS_TEX_ID), 2);
        atlas.invalidate();
        uploads.clear();
        atlas.ensure_initialized(&mut uploads);
        assert_eq!(
            whole(&uploads, COLOR_ATLAS_TEX_ID),
            0,
            "nobody needs it yet"
        );
    }
}
