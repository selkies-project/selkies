/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! The fonts a native program carries, and what draws them.
//!
//! The marks and prompts are drawn of them everywhere, and Latin, Greek, and Cyrillic text for a
//! device that has no fonts of its own. In a page the browser does all of it, so none of this is
//! in the module.

use swash::scale::{Render, ScaleContext, Source};
use swash::zeno::Format;
use swash::{Charmap, FontRef, GlyphMetrics};

use crate::font::{Drawn, Face, FontMetrics, Ink, RasterizedGlyph, Type, together};

static TEXT_FACES: [&[u8]; 4] = [
    include_bytes!("../assets/fonts/NotoSans-Regular.ttf"),
    include_bytes!("../assets/fonts/NotoSans-Bold.ttf"),
    include_bytes!("../assets/fonts/NotoSansMono-Regular.ttf"),
    include_bytes!("../assets/fonts/NotoSansMono-Bold.ttf"),
];
static FONT_ICONS: &[u8] = include_bytes!("../assets/fonts/Phosphor.ttf");
static FONT_PROMPTS: &[u8] = include_bytes!("../assets/fonts/PromptFont.ttf");

/// The bundled faces of text, for a system that has none of its own.
pub const fn text_faces() -> [&'static [u8]; 4] {
    TEXT_FACES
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

/// A letter as it stands in text from the right: what opens there closes here.
const fn mirrored(c: char) -> char {
    match c {
        '(' => ')',
        ')' => '(',
        '[' => ']',
        ']' => '[',
        '{' => '}',
        '}' => '{',
        '<' => '>',
        '>' => '<',
        '«' => '»',
        '»' => '«',
        '‹' => '›',
        '›' => '‹',
        other => other,
    }
}

/// The fonts the interface carries: the marks and prompts, and in a native build a Latin, Greek,
/// and Cyrillic text face for a device that has none.
pub struct Bundled {
    text: [Cut; 4],
    marks: [Cut; 2],
    scaler: ScaleContext,
}

impl Default for Bundled {
    fn default() -> Self {
        Self {
            text: TEXT_FACES.map(Cut::of),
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
            text.chars().rev().map(mirrored).collect()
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
                drawn.push(Drawn {
                    left: at.left + pen as i32,
                    top: at.top,
                    width: at.width,
                    height: at.height,
                    ink: Ink::Text(image.data),
                });
            }
            pen += cut.widths(size).advance_width(id);
        }
        together(pen, &drawn)
    }
}
