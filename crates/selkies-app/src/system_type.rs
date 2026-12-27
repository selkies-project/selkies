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

use cosmic_text::{
    Attrs, Buffer, Family, FontSystem, Metrics, Shaping, SwashCache, SwashContent, Weight,
};
use selkies_ui::bundled::Bundled;
use selkies_ui::font::{Face, FontMetrics, RasterizedGlyph, Type, together};

/// The device's fonts, once they were needed.
struct Fonts {
    system: FontSystem,
    cache: SwashCache,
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
        let fonts = self.fonts.get_or_insert_with(|| Fonts {
            system: FontSystem::new(),
            cache: SwashCache::new(),
        });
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
        buffer.set_text(text, &attrs, Shaping::Advanced, None);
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
                // The interface colors its text, so of a colored picture the shape is taken.
                let alpha = match image.content {
                    SwashContent::Mask => image.data.clone(),
                    SwashContent::Color | SwashContent::SubpixelMask => image
                        .data
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .map(|pixel| pixel[3])
                        .collect(),
                };
                let place = image.placement;
                drawn.push((
                    at.x + place.left,
                    place.top - at.y,
                    place.width,
                    place.height,
                    alpha,
                ));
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
}
