/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! Letters of the device's own fonts.
//!
//! The interface's bundled face draws what it has, so that the program looks the same everywhere,
//! and the system's fonts everything else: a text is shaped as its script asks, and each letter
//! comes from the first font that has it. The fonts are looked for when the first such letter
//! comes up, so a program in a language of the bundled face never reads the system's.
//!
//! Emoji come from the system's font of emoji, in their colors. Other fonts have plain drawings of
//! some, which would be found first.

use cosmic_text::{
    Attrs, Buffer, Family, FontSystem, Metrics, Shaping, SwashCache, SwashContent, Weight,
};
use selkies_ui::bundled::{self, Bundled};
use selkies_ui::font::{Drawn, Face, FontMetrics, Ink, RasterizedGlyph, Type, together};

/// The device's fonts, once they were needed.
struct Fonts {
    system: FontSystem,
    cache: SwashCache,
    /// The family of the emoji, where there is one.
    emoji: Option<&'static str>,
}

/// The families of emoji that systems come with, and that others are given.
const EMOJI: [&str; 6] = [
    "Apple Color Emoji",
    "Segoe UI Emoji",
    "Noto Color Emoji",
    "Twitter Color Emoji",
    "Twemoji",
    "JoyPixels",
];

impl Fonts {
    fn read() -> Self {
        Self::of(FontSystem::new())
    }

    /// The fonts of `system`, or the bundled ones where it has none: what lays text out does not go
    /// without any.
    fn of(mut system: FontSystem) -> Self {
        if system.db().is_empty() {
            for face in bundled::text_faces() {
                system.db_mut().load_font_data(face.to_vec());
            }
        }
        let has = |family: &&str| {
            let mut faces = system.db().faces();
            faces.any(|face| face.families.iter().any(|(name, _)| name == family))
        };
        let emoji = EMOJI.into_iter().find(has);
        Self {
            system,
            cache: SwashCache::new(),
            emoji,
        }
    }
}

/// Whether a letter is an emoji without being asked to be one.
const fn is_emoji(c: char) -> bool {
    matches!(c,
        '\u{1f000}'..='\u{1f0ff}' | '\u{1f18e}' | '\u{1f191}'..='\u{1f19a}' | '\u{1f1e6}'..='\u{1f1ff}'
        | '\u{1f201}'..='\u{1f265}' | '\u{1f300}'..='\u{1f6ff}' | '\u{1f7e0}'..='\u{1f7ff}'
        | '\u{1f90c}'..='\u{1faff}'
        | '\u{231a}' | '\u{231b}' | '\u{23e9}'..='\u{23ec}' | '\u{23f0}' | '\u{23f3}' | '\u{25fd}' | '\u{25fe}'
        | '\u{2614}' | '\u{2615}' | '\u{2648}'..='\u{2653}' | '\u{267f}' | '\u{2693}' | '\u{26a1}' | '\u{26aa}'
        | '\u{26ab}' | '\u{26bd}' | '\u{26be}' | '\u{26c4}' | '\u{26c5}' | '\u{26ce}' | '\u{26d4}' | '\u{26ea}'
        | '\u{26f2}' | '\u{26f3}' | '\u{26f5}' | '\u{26fa}' | '\u{26fd}' | '\u{2705}' | '\u{270a}' | '\u{270b}'
        | '\u{2728}' | '\u{274c}' | '\u{274e}' | '\u{2753}'..='\u{2755}' | '\u{2757}' | '\u{2795}'..='\u{2797}'
        | '\u{27b0}' | '\u{27bf}' | '\u{2b1b}' | '\u{2b1c}' | '\u{2b50}' | '\u{2b55}')
}

/// Whether a letter goes with the emoji before it: a choice of its look, a joiner, the frame of a key,
/// or the letters of a flag.
const fn goes_with(c: char) -> bool {
    matches!(
        c,
        '\u{fe0f}' | '\u{200d}' | '\u{20e3}' | '\u{e0020}'..='\u{e007f}'
    )
}

/// A text in parts that are emoji, whole with all that goes with each, and parts that are not.
fn parts(text: &str) -> Vec<(&str, bool)> {
    let mut out: Vec<(usize, bool)> = Vec::new();
    let mut letters = text.char_indices().peekable();
    // Whether the letter before was joined to the next one.
    let mut joined = false;
    while let Some((at, c)) = letters.next() {
        let next = letters.peek().map(|(_, next)| *next);
        // The one that asks for a plain drawing is no emoji, whatever it is by itself.
        let emoji = next == Some('\u{fe0f}') || (is_emoji(c) && next != Some('\u{fe0e}'));
        let last = out.last().is_some_and(|(_, emoji)| *emoji);
        let emoji = emoji || (last && (joined || goes_with(c)));
        joined = c == '\u{200d}';
        if out.is_empty() || last != emoji {
            out.push((at, emoji));
        }
    }
    let ends = out.iter().skip(1).map(|(at, _)| *at);
    let ends = ends.chain([text.len()]);
    out.iter()
        .zip(ends)
        .map(|((at, emoji), end)| (&text[*at..end], *emoji))
        .collect()
}

/// Draws the bundled face's letters with it, and the rest with the device's fonts.
#[derive(Default)]
pub struct SystemType {
    bundled: Bundled,
    fonts: Option<Fonts>,
}

impl SystemType {
    /// Whether the bundled face has all of a text, none of which joins or stacks.
    fn is_bundled(&self, face: Face, text: &str) -> bool {
        let plain = |c: char| {
            c < '\u{300}'
                || matches!(c, '\u{370}'..='\u{482}' | '\u{48a}'..='\u{52f}' | '\u{1e00}'..='\u{2bff}')
        };
        matches!(face, Face::Icons | Face::Prompts)
            || text.chars().all(|c| plain(c) && self.bundled.has(face, c))
    }

    /// Shapes a text, and hands it out with the fonts it is drawn from.
    fn shaped(&mut self, face: Face, size: f32, text: &str) -> (Buffer, &mut Fonts) {
        let fonts = self.fonts.get_or_insert_with(Fonts::read);
        let family = if matches!(face, Face::Mono | Face::MonoBold) {
            Family::Monospace
        } else {
            Family::SansSerif
        };
        let bold = matches!(face, Face::Bold | Face::MonoBold);
        let attrs =
            Attrs::new()
                .family(family)
                .weight(if bold { Weight::BOLD } else { Weight::NORMAL });
        let mut buffer = Buffer::new(&mut fonts.system, Metrics::new(size, size * 1.25));
        buffer.set_size(None, None);
        let of_emoji = fonts
            .emoji
            .map(|name| Attrs::new().family(Family::Name(name)));
        let spans = parts(text).into_iter().map(|(part, emoji)| {
            let own = of_emoji.as_ref().filter(|_| emoji);
            (part, own.unwrap_or(&attrs).clone())
        });
        buffer.set_rich_text(spans, &attrs, Shaping::Advanced, None);
        buffer.shape_until_scroll(&mut fonts.system, false);
        (buffer, fonts)
    }
}

impl Type for SystemType {
    fn metrics(&mut self, face: Face, size: f32) -> FontMetrics {
        self.bundled.metrics(face, size)
    }

    fn advance(&mut self, face: Face, size: f32, text: &str, from_right: bool) -> f32 {
        if self.is_bundled(face, text) {
            return self.bundled.advance(face, size, text, from_right);
        }
        let (buffer, _) = self.shaped(face, size, text);
        buffer
            .layout_runs()
            .map(|run| run.line_w)
            .fold(0.0, f32::max)
    }

    fn raster(&mut self, face: Face, size: f32, text: &str, from_right: bool) -> RasterizedGlyph {
        if self.is_bundled(face, text) {
            return self.bundled.raster(face, size, text, from_right);
        }
        let (buffer, fonts) = self.shaped(face, size, text);
        let mut advance = 0.0_f32;
        let mut drawn = Vec::new();
        for run in buffer.layout_runs() {
            advance = advance.max(run.line_w);
            for glyph in run.glyphs {
                let at = glyph.physical((0.0, 0.0), 1.0);
                let Some(image) = fonts
                    .cache
                    .get_image(&mut fonts.system, at.cache_key)
                    .as_ref()
                else {
                    continue;
                };
                let ink = match image.content {
                    SwashContent::Mask => Ink::Text(image.data.clone()),
                    SwashContent::Color => Ink::Own(image.data.clone()),
                    // The interface smooths its text in gray.
                    SwashContent::SubpixelMask => {
                        let pixels = image.data.as_chunks::<4>().0.iter();
                        Ink::Text(pixels.map(|pixel| pixel[3]).collect())
                    }
                };
                let place = image.placement;
                drawn.push(Drawn {
                    left: at.x + place.left,
                    top: place.top - at.y,
                    width: place.width,
                    height: place.height,
                    ink,
                });
            }
        }
        together(advance, &drawn)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn letters_of_the_bundled_face_do_not_look_for_the_systems_fonts() {
        let mut letters = SystemType::default();
        assert!(letters.advance(Face::Regular, 14.0, "Größe Скорость", false) > 50.0);
        assert!(letters.fonts.is_none());
    }

    #[test]
    fn a_text_without_a_font_is_not_a_fault() {
        let mut letters = SystemType::default();
        for text in ["설정", "الشبكة", "सेटिंग्स", "ตั้งค่า", "\u{10ffff}", "\u{301}"]
        {
            let glyph = letters.raster(Face::Bold, 28.0, text, text == "الشبكة");
            assert_eq!(
                glyph.alpha.len(),
                glyph.width as usize * glyph.height as usize
            );
            assert!(glyph.advance >= 0.0);
        }
    }

    #[test]
    fn a_system_without_any_font_is_not_a_fault() {
        let db = cosmic_text::fontdb::Database::new();
        let bare = FontSystem::new_with_locale_and_db("en-US".to_owned(), db);
        let mut letters = SystemType {
            fonts: Some(Fonts::of(bare)),
            ..SystemType::default()
        };
        for face in [Face::Regular, Face::Bold, Face::Mono, Face::MonoBold] {
            for text in ["설정", "الشبكة", "a\u{1f600}", "\u{301}", "\u{10ffff}"] {
                let _ = letters.raster(face, 28.0, text, false);
            }
        }
        // What the bundled faces have of it is there.
        assert!(letters.advance(Face::Regular, 28.0, "wide 설", false) > 50.0);
    }

    #[test]
    fn emoji_are_found_whole_and_letters_left_alone() {
        let emoji = |text| -> Vec<&str> {
            let parts = parts(text).into_iter();
            parts.filter(|part| part.1).map(|part| part.0).collect()
        };
        assert_eq!(emoji("한글\u{1f600}\u{1f3b5}!"), ["\u{1f600}\u{1f3b5}"]);
        let family = "\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}";
        let among = format!("a{family}b");
        assert_eq!(emoji(&among), [family]);
        // A heart is one if it is asked to be, also with a tone of skin or joined to another.
        assert_eq!(emoji("\u{2764}\u{fe0f}\u{2764}"), ["\u{2764}\u{fe0f}"]);
        assert_eq!(emoji("1\u{fe0f}\u{20e3}1"), ["1\u{fe0f}\u{20e3}"]);
        assert_eq!(
            emoji("\u{1f44b}\u{1f3fd}\u{231a}\u{fe0e}"),
            ["\u{1f44b}\u{1f3fd}"]
        );
        let runner = "\u{1f3c3}\u{200d}\u{2640}\u{fe0f}";
        assert_eq!(emoji(runner), [runner]);
        assert!(emoji("e\u{301} \u{200d}\u{641}").is_empty() && emoji("").is_empty());
        assert_eq!(parts("ab"), [("ab", false)]);
    }

    #[test]
    fn an_emoji_has_its_own_colors_and_the_word_beside_it_the_texts() {
        let mut letters = SystemType::default();
        let alone = letters.raster(Face::Regular, 28.0, "\u{1f600}", false);
        let Some(color) = alone.color else {
            eprintln!("this system has no font with colors to try");
            return;
        };
        let covered = |alpha: &[u8]| alpha.iter().filter(|a| **a > 0).count();
        assert_eq!(color.len(), alone.alpha.len() * 4);
        assert_eq!(covered(&alone.alpha), 0);
        let vivid = |pixel: &&[u8; 4]| pixel[3] > 200 && pixel[0].abs_diff(pixel[2]) > 80;
        assert!(color.as_chunks::<4>().0.iter().filter(vivid).count() > 100);

        let both = letters.raster(Face::Regular, 28.0, "한글\u{1f600}", false);
        assert!(covered(&both.alpha) > 50 && both.color.is_some());
    }
}
