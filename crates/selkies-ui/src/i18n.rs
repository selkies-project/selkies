/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The interface's languages.
//!
//! The strings are the web dashboard's dictionaries, flattened to one table of dotted keys per
//! [`Locale`]. A native program carries all of them (`locales/*.json`, which
//! `web/selkies-dashboard/locales.ts` writes); a WebAssembly module carries English alone, and the
//! page [`install`]s the table of the language it shows. [`Locale::from_tag`] follows the rules of
//! `web/selkies-dashboard/src/i18n.ts`. [`Translator`] looks a key up in its language, then in
//! English, then shows the key itself.

use std::collections::HashMap;
use std::fmt;
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};

/// One language's strings by dotted key.
type Table = HashMap<String, String>;

/// The tables, by [`Locale::index`], each read once.
static TABLES: [OnceLock<Table>; Locale::ALL.len()] =
    [const { OnceLock::new() }; Locale::ALL.len()];

/// The dictionary this build carries for `locale`, or `None` where the host brings it.
const fn bundled(locale: Locale) -> Option<&'static str> {
    #[cfg(not(target_family = "wasm"))]
    return Some(match locale {
        Locale::En => include_str!("../locales/en.json"),
        Locale::Es => include_str!("../locales/es.json"),
        Locale::ZhCn => include_str!("../locales/zh_cn.json"),
        Locale::ZhTw => include_str!("../locales/zh_tw.json"),
        Locale::Hi => include_str!("../locales/hi.json"),
        Locale::Pt => include_str!("../locales/pt.json"),
        Locale::Fr => include_str!("../locales/fr.json"),
        Locale::Ru => include_str!("../locales/ru.json"),
        Locale::De => include_str!("../locales/de.json"),
        Locale::Tr => include_str!("../locales/tr.json"),
        Locale::It => include_str!("../locales/it.json"),
        Locale::Nl => include_str!("../locales/nl.json"),
        Locale::Ar => include_str!("../locales/ar.json"),
        Locale::Ko => include_str!("../locales/ko.json"),
        Locale::Ja => include_str!("../locales/ja.json"),
        Locale::Vi => include_str!("../locales/vi.json"),
        Locale::Th => include_str!("../locales/th.json"),
        Locale::Fil => include_str!("../locales/fil.json"),
        Locale::Da => include_str!("../locales/da.json"),
    });
    #[cfg(target_family = "wasm")]
    match locale {
        Locale::En => Some(include_str!("../locales/en.json")),
        _ => None,
    }
}

/// Gives `locale` the strings of `json`, a flat table of dotted keys. The first table a language
/// gets is the one it keeps.
///
/// # Errors
///
/// Returns what is wrong with `json`.
pub fn install(locale: Locale, json: &str) -> Result<(), String> {
    let table = serde_json::from_str::<Table>(json).map_err(|err| err.to_string())?;
    let _ = TABLES[locale.index()].set(table);
    Ok(())
}

/// The string `key` names in `locale`.
fn lookup(locale: Locale, key: &str) -> Option<&'static str> {
    let cell = &TABLES[locale.index()];
    let table = match cell.get() {
        Some(table) => table,
        None => {
            let json = bundled(locale)?;
            cell.get_or_init(|| serde_json::from_str(json).unwrap_or_default())
        }
    };
    table.get(key).map(String::as_str)
}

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

    /// Its place in [`TABLES`].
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
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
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
        lookup(self.locale, key)
            .or_else(|| lookup(Locale::En, key))
            .unwrap_or(key)
    }

    /// Looks up `key` and substitutes `{name}` placeholders from `vars`.
    ///
    /// Placeholders whose names do not appear in `vars` are preserved verbatim so incomplete
    /// interpolation stays visible rather than silently blanking text.
    pub fn t_fmt(&self, key: &str, vars: &[(&str, &str)]) -> String {
        interpolate(self.t(key), vars)
    }

    /// A phrase with a number in it, in the form the language has for that number, by the rules of
    /// the Unicode CLDR as a browser's `Intl.PluralRules` has them: `{key}One`, `{key}Few`, and so
    /// on, or `key` itself where there is none.
    pub fn counted(&self, key: &str, count: usize) -> String {
        let (ones, tens) = (count % 10, count % 100);
        let form = match self.locale {
            Locale::Ar => match (count, tens) {
                (0, _) => "Zero",
                (1, _) => "One",
                (2, _) => "Two",
                (_, 3..=10) => "Few",
                (_, 11..) => "Many",
                _ => "Other",
            },
            Locale::Ru => match (ones, tens) {
                (1, 1 | 21..) => "One",
                (2..=4, ..=4 | 22..) => "Few",
                _ => "Many",
            },
            Locale::Fr | Locale::Hi | Locale::Pt if count == 0 => "One",
            Locale::ZhCn | Locale::ZhTw | Locale::Ko | Locale::Ja | Locale::Vi | Locale::Th => {
                "Other"
            }
            _ if count == 1 => "One",
            _ => "Other",
        };
        let own = format!("{key}{form}");
        let held = lookup(self.locale, &own).unwrap_or_else(|| self.t(key));
        interpolate(held, &[("count", &count.to_string())])
    }

    /// The name of a control whose string also words its value (`Video CRF ({crf}):`): the string
    /// without the part that holds the placeholder and without its colon.
    pub fn name(&self, key: &str) -> String {
        let text = self.t(key);
        let Some(brace) = text.find('{') else {
            return strip_trailing_colon(text).to_owned();
        };
        let (before, after) = (&text[..brace], &text[brace..]);
        let opened = before.rfind(['(', '\u{ff08}']);
        let rest = opened
            .and_then(|_| after.split_once([')', '\u{ff09}']))
            .map_or("", |(_, rest)| rest);
        let mut name = before[..opened.unwrap_or(brace)].trim_end().to_owned();
        let rest = strip_trailing_colon(rest).trim();
        if !rest.is_empty() {
            name.push(' ');
            name.push_str(rest);
        }
        strip_trailing_colon(&name).trim().to_owned()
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
    fn a_name_leaves_out_the_value_its_string_words() {
        let en = Translator::new(Locale::En);
        assert_eq!(en.name("sections.video.crfLabel"), "Video CRF");
        assert_eq!(
            en.name("sections.video.framerateLabel"),
            "Frames per second"
        );
        assert_eq!(en.name("sections.video.jpegQualityLabel"), "Base Quality");
        assert_eq!(en.name("sections.video.tenBitLabel"), "10-bit Color");
        for locale in Locale::ALL {
            for key in [
                "sections.video.crfLabel",
                "sections.video.bitrateLabel",
                "sections.video.framerateLabel",
                "sections.video.jpegQualityLabel",
                "sections.audio.bitrateLabel",
            ] {
                let name = Translator::new(locale).name(key);
                assert!(
                    !name.is_empty() && !name.contains(['{', '}']),
                    "{locale}: {key} = {name}"
                );
                assert!(
                    !name.ends_with([':', '\u{ff1a}', '(']),
                    "{locale}: {key} = {name}"
                );
            }
        }
    }

    #[test]
    fn every_language_has_a_string_of_its_own_for_every_dashboard_key() {
        for locale in Locale::ALL {
            assert!(lookup(locale, "sections.video.title").is_some(), "{locale}");
            assert!(lookup(locale, "common.close").is_some(), "{locale}");
        }
    }
}
