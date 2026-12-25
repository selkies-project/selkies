/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Internationalization support covering all 19 Selkies locales.
//!
//! [`Locale`] maps BCP-47 language tags to the compiled dictionary table in
//! [`crate::i18n_data`] using the same resolution rules as `web/selkies-dashboard/src/i18n.ts`
//! (including Traditional vs. Simplified Chinese script/region disambiguation and right-to-left
//! detection for Arabic). [`Translator`] performs zero-allocation static lookups with English
//! fallback, `{name}` placeholder interpolation, and trailing-colon stripping for form labels.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::i18n_data;

/// Supported Selkies UI locales, matching the 19 dictionaries in `translations.ts`.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Locale {
    /// English (default fallback locale).
    #[default]
    En,
    /// Spanish.
    Es,
    /// Simplified Chinese.
    ZhCn,
    /// Traditional Chinese.
    ZhTw,
    /// Hindi.
    Hi,
    /// Portuguese.
    Pt,
    /// French.
    Fr,
    /// Russian.
    Ru,
    /// German.
    De,
    /// Turkish.
    Tr,
    /// Italian.
    It,
    /// Dutch.
    Nl,
    /// Arabic (right-to-left).
    Ar,
    /// Korean.
    Ko,
    /// Japanese.
    Ja,
    /// Vietnamese.
    Vi,
    /// Thai.
    Th,
    /// Filipino.
    Fil,
    /// Danish.
    Da,
}

impl Locale {
    /// Every supported Selkies locale in canonical dictionary order.
    pub const ALL: [Locale; 19] = [
        Locale::En,
        Locale::Es,
        Locale::ZhCn,
        Locale::ZhTw,
        Locale::Hi,
        Locale::Pt,
        Locale::Fr,
        Locale::Ru,
        Locale::De,
        Locale::Tr,
        Locale::It,
        Locale::Nl,
        Locale::Ar,
        Locale::Ko,
        Locale::Ja,
        Locale::Vi,
        Locale::Th,
        Locale::Fil,
        Locale::Da,
    ];

    /// Canonical Selkies dictionary code (`"en"`, `"zh_cn"`, `"zh_tw"`, etc.).
    pub const fn code(self) -> &'static str {
        match self {
            Locale::En => "en",
            Locale::Es => "es",
            Locale::ZhCn => "zh_cn",
            Locale::ZhTw => "zh_tw",
            Locale::Hi => "hi",
            Locale::Pt => "pt",
            Locale::Fr => "fr",
            Locale::Ru => "ru",
            Locale::De => "de",
            Locale::Tr => "tr",
            Locale::It => "it",
            Locale::Nl => "nl",
            Locale::Ar => "ar",
            Locale::Ko => "ko",
            Locale::Ja => "ja",
            Locale::Vi => "vi",
            Locale::Th => "th",
            Locale::Fil => "fil",
            Locale::Da => "da",
        }
    }

    /// Zero-based index into each row of [`crate::i18n_data::ENTRIES`].
    pub(crate) const fn index(self) -> usize {
        match self {
            Locale::En => 0,
            Locale::Es => 1,
            Locale::ZhCn => 2,
            Locale::ZhTw => 3,
            Locale::Hi => 4,
            Locale::Pt => 5,
            Locale::Fr => 6,
            Locale::Ru => 7,
            Locale::De => 8,
            Locale::Tr => 9,
            Locale::It => 10,
            Locale::Nl => 11,
            Locale::Ar => 12,
            Locale::Ko => 13,
            Locale::Ja => 14,
            Locale::Vi => 15,
            Locale::Th => 16,
            Locale::Fil => 17,
            Locale::Da => 18,
        }
    }

    /// Resolves a BCP-47 or underscore-delimited language tag to the nearest supported [`Locale`].
    ///
    /// Chinese tags carrying `Hant`, `TW`, `HK`, or `MO` subtags map to [`Locale::ZhTw`]; all
    /// other Chinese tags map to [`Locale::ZhCn`]. Unrecognized or empty tags fall back to
    /// [`Locale::En`].
    pub fn from_tag(tag: &str) -> Locale {
        let trimmed = tag.trim();
        let mut parts = trimmed.split(['-', '_']).filter(|part| !part.is_empty());
        let Some(primary) = parts.next() else {
            return Locale::En;
        };

        if primary.eq_ignore_ascii_case("zh") {
            let is_traditional = parts.any(|part| {
                part.eq_ignore_ascii_case("hant")
                    || part.eq_ignore_ascii_case("tw")
                    || part.eq_ignore_ascii_case("hk")
                    || part.eq_ignore_ascii_case("mo")
            });
            return if is_traditional {
                Locale::ZhTw
            } else {
                Locale::ZhCn
            };
        }

        if primary.eq_ignore_ascii_case("en") {
            Locale::En
        } else if primary.eq_ignore_ascii_case("es") {
            Locale::Es
        } else if primary.eq_ignore_ascii_case("hi") {
            Locale::Hi
        } else if primary.eq_ignore_ascii_case("pt") {
            Locale::Pt
        } else if primary.eq_ignore_ascii_case("fr") {
            Locale::Fr
        } else if primary.eq_ignore_ascii_case("ru") {
            Locale::Ru
        } else if primary.eq_ignore_ascii_case("de") {
            Locale::De
        } else if primary.eq_ignore_ascii_case("tr") {
            Locale::Tr
        } else if primary.eq_ignore_ascii_case("it") {
            Locale::It
        } else if primary.eq_ignore_ascii_case("nl") {
            Locale::Nl
        } else if primary.eq_ignore_ascii_case("ar") {
            Locale::Ar
        } else if primary.eq_ignore_ascii_case("ko") {
            Locale::Ko
        } else if primary.eq_ignore_ascii_case("ja") {
            Locale::Ja
        } else if primary.eq_ignore_ascii_case("vi") {
            Locale::Vi
        } else if primary.eq_ignore_ascii_case("th") {
            Locale::Th
        } else if primary.eq_ignore_ascii_case("fil") {
            Locale::Fil
        } else if primary.eq_ignore_ascii_case("da") {
            Locale::Da
        } else {
            Locale::En
        }
    }

    /// Returns `true` for right-to-left locales ([`Locale::Ar`]).
    pub const fn is_rtl(self) -> bool {
        matches!(self, Locale::Ar)
    }
}

impl fmt::Display for Locale {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())
    }
}

/// Stateless translator bound to a single [`Locale`] with English fallback.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Translator {
    locale: Locale,
}

impl Translator {
    /// Creates a translator targeting `locale`.
    pub const fn new(locale: Locale) -> Self {
        Self { locale }
    }

    /// Returns the active [`Locale`] of this translator.
    pub const fn locale(&self) -> Locale {
        self.locale
    }

    /// Looks up `key` in the active locale, falling back to English and then `key` itself.
    ///
    /// When `key` is a `&'static str` literal, the returned slice also carries `'static` lifetime.
    pub fn t<'a>(&self, key: &'a str) -> &'a str {
        i18n_data::lookup(self.locale, key)
            .or_else(|| i18n_data::lookup(Locale::En, key))
            .unwrap_or(key)
    }

    /// Looks up `key` and substitutes `{name}` placeholders from `vars`.
    ///
    /// Placeholders whose names do not appear in `vars` are preserved verbatim so incomplete
    /// interpolation stays visible rather than silently blanking text.
    pub fn t_fmt(&self, key: &str, vars: &[(&str, &str)]) -> String {
        interpolate(self.t(key), vars)
    }

    /// Label variant of [`Translator::t`], stripping a trailing ASCII `:` or fullwidth `：`
    /// along with trailing whitespace.
    pub fn tl(&self, key: &str) -> String {
        strip_trailing_colon(self.t(key)).to_owned()
    }
}

fn strip_trailing_colon(text: &str) -> &str {
    let trimmed = text.trim_end();
    trimmed
        .strip_suffix(':')
        .or_else(|| trimmed.strip_suffix('\u{ff1a}'))
        .map_or(text, str::trim_end)
}

fn interpolate(template: &str, vars: &[(&str, &str)]) -> String {
    if vars.is_empty() || !template.contains('{') {
        return template.to_owned();
    }
    let mut out = String::with_capacity(template.len());
    let bytes = template.as_bytes();
    let mut pos = 0;
    while pos < bytes.len() {
        if bytes[pos] == b'{'
            && let Some(rel_end) = template[pos + 1..].find('}')
        {
            let name = &template[pos + 1..pos + 1 + rel_end];
            if !name.is_empty()
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
                && let Some((_, value)) = vars.iter().find(|(k, _)| *k == name)
            {
                out.push_str(value);
                pos += rel_end + 2;
                continue;
            }
        }
        let ch = template[pos..]
            .chars()
            .next()
            .expect("pos always lands on a UTF-8 char boundary");
        out.push(ch);
        pos += ch.len_utf8();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locale_all_has_nineteen_unique_codes_and_indices() {
        assert_eq!(Locale::ALL.len(), 19);
        for (idx, locale) in Locale::ALL.iter().copied().enumerate() {
            assert_eq!(locale.index(), idx);
            assert_eq!(Locale::from_tag(locale.code()), locale);
            assert_eq!(locale.is_rtl(), locale == Locale::Ar);
        }
    }

    #[test]
    fn from_tag_matches_bcp47_and_chinese_script_rules() {
        assert_eq!(Locale::from_tag("en-US"), Locale::En);
        assert_eq!(Locale::from_tag("es-419"), Locale::Es);
        assert_eq!(Locale::from_tag("zh"), Locale::ZhCn);
        assert_eq!(Locale::from_tag("zh-CN"), Locale::ZhCn);
        assert_eq!(Locale::from_tag("zh-Hans-SG"), Locale::ZhCn);
        assert_eq!(Locale::from_tag("zh-TW"), Locale::ZhTw);
        assert_eq!(Locale::from_tag("zh-Hant"), Locale::ZhTw);
        assert_eq!(Locale::from_tag("zh-Hant-HK"), Locale::ZhTw);
        assert_eq!(Locale::from_tag("zh_MO"), Locale::ZhTw);
        assert_eq!(Locale::from_tag("ar-SA"), Locale::Ar);
        assert_eq!(Locale::from_tag("fil-PH"), Locale::Fil);
        assert_eq!(Locale::from_tag("ja-JP"), Locale::Ja);
        assert_eq!(Locale::from_tag("unknown-ZZ"), Locale::En);
        assert_eq!(Locale::from_tag(""), Locale::En);
    }

    #[test]
    fn translator_interpolates_and_strips_colons() {
        let en = Translator::new(Locale::En);
        assert_eq!(en.locale(), Locale::En);
        assert_eq!(en.t("sections.video.title"), "Video Settings");
        assert_eq!(en.tl("sections.video.encoderLabel"), "Encoder");
        assert_eq!(
            en.t_fmt("sections.video.framerateLabel", &[("framerate", "60")]),
            "Frames per second (60 FPS):"
        );
        assert_eq!(
            en.t_fmt("sections.video.framerateLabel", &[("unused", "1")]),
            "Frames per second ({framerate} FPS):"
        );
        assert_eq!(en.t("nonexistent.key"), "nonexistent.key");

        let zh = Translator::new(Locale::ZhCn);
        assert!(!zh.tl("sections.video.encoderLabel").ends_with('\u{ff1a}'));
        assert!(!zh.tl("sections.video.encoderLabel").ends_with(':'));
    }

    #[test]
    fn every_english_key_resolves_and_all_nineteen_locales_are_populated() {
        assert!(i18n_data::ENTRIES.len() >= 100);
        for window in i18n_data::ENTRIES.windows(2) {
            assert!(
                window[0].0 < window[1].0,
                "i18n_data::ENTRIES must stay strictly sorted: {} >= {}",
                window[0].0,
                window[1].0
            );
        }
        let en = Translator::new(Locale::En);
        for &(key, values) in i18n_data::ENTRIES {
            let resolved = en.t(key);
            assert!(!resolved.is_empty(), "empty English value for {key}");
            assert_eq!(resolved, values[0], "lookup mismatch for {key}");
            for locale in Locale::ALL {
                let localized = Translator::new(locale).t(key);
                assert!(
                    !localized.is_empty(),
                    "empty translation for {key} in {}",
                    locale.code()
                );
                assert!(
                    !localized.contains('\u{2014}'),
                    "em dash forbidden in translation for {key} in {}",
                    locale.code()
                );
            }
        }
    }
}
