/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! File-driven quality preset catalogs and built-in placeholder defaults.
//!
//! Preset definitions are loaded from an external JSON file path configured by the deployment so
//! operators can tune bitrates, frame rates, encoders, and chroma profiles without recompiling
//! any UI shell. When no catalog file is provided, [`PresetCatalog::placeholders`] supplies four
//! concise placeholder presets clearly identified as defaults to be overridden.
//!
//! All parsing enforces strict size and count limits ([`MAX_PRESET_FILE_BYTES`] and
//! [`MAX_PRESETS`]) so untrusted catalog files cannot exhaust memory or break UI layouts.

use std::collections::HashSet;
use std::fmt;
use std::fs::File;
use std::io::Read;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::i18n::{Locale, Translator};

/// Supported schema version for serialized [`PresetCatalog`] files.
pub const PRESET_CATALOG_VERSION: u32 = 1;

/// Maximum byte size accepted when loading or parsing a preset catalog file (256 KiB).
pub const MAX_PRESET_FILE_BYTES: usize = 256 * 1024;

/// Maximum number of presets permitted in a single catalog.
pub const MAX_PRESETS: usize = 32;

/// Maximum length in bytes for a preset identifier.
pub const MAX_PRESET_ID_LEN: usize = 64;

/// Maximum length in Unicode scalar values for a preset display label.
pub const MAX_PRESET_LABEL_LEN: usize = 64;

/// The words of the built-in presets, by the preset's id: its label's key and its summary's.
const PLACEHOLDER_WORDS: [(&str, &str, &str); 4] = [
    ("placeholder_crisp", "presets.crisp", "presets.crispHint"),
    (
        "placeholder_balanced",
        "presets.balanced",
        "presets.balancedHint",
    ),
    (
        "placeholder_low_bandwidth",
        "presets.lowBandwidth",
        "presets.lowBandwidthHint",
    ),
    ("placeholder_cinema", "presets.cinema", "presets.cinemaHint"),
];

/// Single streaming quality preset entry rendered in UI shells and applied by the host.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct QualityPreset {
    /// Stable ASCII identifier (`[a-zA-Z0-9_-]`, up to 64 characters).
    pub id: String,
    /// Terse human-readable label displayed in preset pickers (up to 64 characters).
    pub label: String,
    /// Short one-line description of the preset's trade-off.
    pub summary: String,
    /// Target video bitrate in kilobits per second, when set by this preset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video_bitrate_kbps: Option<u32>,
    /// Target frames per second, when set by this preset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub framerate: Option<u32>,
    /// Constant rate factor / quantization target, when set by this preset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub crf: Option<u8>,
    /// Preferred video encoder name (for example `x264enc`, `nvenc`, or `vaapi`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encoder: Option<String>,
    /// Whether paint-over-quality refinement is enabled for static frames.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub use_paint_over_quality: Option<bool>,
    /// Whether 10-bit color encoding is requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ten_bit: Option<bool>,
    /// Whether 4:4:4 chroma subsampling is requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chroma_444: Option<bool>,
}

impl QualityPreset {
    /// The label and the summary as shown in `t`'s language: a built-in preset's are translated,
    /// and what an operator wrote is shown as written, also under a built-in one's id.
    pub fn words(&self, t: Translator) -> (&str, &str) {
        let Some((_, label, summary)) = PLACEHOLDER_WORDS.iter().find(|(id, ..)| *id == self.id)
        else {
            return (&self.label, &self.summary);
        };
        (
            own_words(t, &self.label, label),
            own_words(t, &self.summary, summary),
        )
    }
}

/// What `key` says in `t`'s language where `given` is its English, else `given`.
fn own_words<'a>(t: Translator, given: &'a str, key: &'static str) -> &'a str {
    if Translator::new(Locale::En).t(key) == given {
        t.t(key)
    } else {
        given
    }
}

/// Versioned collection of streaming quality presets.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PresetCatalog {
    /// Catalog schema version; must equal [`PRESET_CATALOG_VERSION`].
    pub version: u32,
    /// Ordered list of validated presets.
    pub presets: Vec<QualityPreset>,
}

/// Error returned when reading, parsing, or validating a [`PresetCatalog`].
#[derive(Debug)]
pub enum PresetError {
    /// Underlying filesystem I/O failure while reading a catalog file.
    Io(std::io::Error),
    /// Input exceeded [`MAX_PRESET_FILE_BYTES`].
    FileTooLarge {
        /// Maximum permitted byte length.
        limit: usize,
    },
    /// Input was not valid preset catalog JSON.
    Json(serde_json::Error),
    /// Catalog schema version does not match [`PRESET_CATALOG_VERSION`].
    UnsupportedVersion {
        /// Schema version found in the input.
        found: u32,
        /// Schema version required by this build.
        expected: u32,
    },
    /// Catalog contained more than [`MAX_PRESETS`] entries.
    TooManyPresets {
        /// Number of presets found.
        count: usize,
        /// Maximum permitted number of presets.
        max: usize,
    },
    /// Preset identifier was empty, longer than 64 bytes, or contained disallowed characters.
    InvalidId {
        /// Offending identifier string.
        id: String,
    },
    /// Two presets in the same catalog shared an identifier.
    DuplicateId {
        /// Repeated identifier string.
        id: String,
    },
    /// Preset label was empty after trimming or exceeded [`MAX_PRESET_LABEL_LEN`] characters.
    InvalidLabel {
        /// Identifier of the preset with the invalid label.
        id: String,
    },
}

impl fmt::Display for PresetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PresetError::Io(err) => write!(f, "failed to read preset catalog: {err}"),
            PresetError::FileTooLarge { limit } => {
                write!(f, "preset catalog exceeds {limit} byte limit")
            }
            PresetError::Json(err) => write!(f, "invalid preset catalog JSON: {err}"),
            PresetError::UnsupportedVersion { found, expected } => {
                write!(
                    f,
                    "unsupported preset catalog version {found} (expected {expected})"
                )
            }
            PresetError::TooManyPresets { count, max } => {
                write!(
                    f,
                    "preset catalog has {count} presets, exceeding maximum {max}"
                )
            }
            PresetError::InvalidId { id } => {
                write!(
                    f,
                    "invalid preset id `{id}` (must be 1..={MAX_PRESET_ID_LEN} ASCII [a-zA-Z0-9_-])"
                )
            }
            PresetError::DuplicateId { id } => write!(f, "duplicate preset id `{id}`"),
            PresetError::InvalidLabel { id } => {
                write!(
                    f,
                    "invalid label for preset `{id}` (must be 1..={MAX_PRESET_LABEL_LEN} chars)"
                )
            }
        }
    }
}

impl std::error::Error for PresetError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            PresetError::Io(err) => Some(err),
            PresetError::Json(err) => Some(err),
            _ => None,
        }
    }
}

impl From<std::io::Error> for PresetError {
    fn from(err: std::io::Error) -> Self {
        PresetError::Io(err)
    }
}

impl From<serde_json::Error> for PresetError {
    fn from(err: serde_json::Error) -> Self {
        PresetError::Json(err)
    }
}

impl PresetCatalog {
    /// Returns built-in placeholder presets used only when no external catalog file is configured.
    ///
    /// Operators should override these placeholders via the preset catalog file path setting.
    pub fn placeholders() -> Self {
        Self {
            version: PRESET_CATALOG_VERSION,
            presets: vec![
                QualityPreset {
                    id: "placeholder_crisp".to_string(),
                    label: "Crisp".to_string(),
                    summary: "Sharp text, and still pictures refined further.".to_string(),
                    video_bitrate_kbps: Some(12_000),
                    framerate: Some(60),
                    crf: Some(18),
                    encoder: None,
                    use_paint_over_quality: Some(true),
                    ten_bit: Some(false),
                    chroma_444: Some(true),
                },
                QualityPreset {
                    id: "placeholder_balanced".to_string(),
                    label: "Balanced".to_string(),
                    summary: "For everyday desktop work.".to_string(),
                    video_bitrate_kbps: Some(8_000),
                    framerate: Some(60),
                    crf: Some(25),
                    encoder: None,
                    use_paint_over_quality: Some(false),
                    ten_bit: Some(false),
                    chroma_444: Some(false),
                },
                QualityPreset {
                    id: "placeholder_low_bandwidth".to_string(),
                    label: "Low Bandwidth".to_string(),
                    summary: "Fewer pictures and less data, for a slow connection.".to_string(),
                    video_bitrate_kbps: Some(2_500),
                    framerate: Some(30),
                    crf: Some(32),
                    encoder: None,
                    use_paint_over_quality: Some(false),
                    ten_bit: Some(false),
                    chroma_444: Some(false),
                },
                QualityPreset {
                    id: "placeholder_cinema".to_string(),
                    label: "Cinema".to_string(),
                    summary: "Smooth video in 10-bit color, for a fast connection.".to_string(),
                    video_bitrate_kbps: Some(20_000),
                    framerate: Some(60),
                    crf: Some(16),
                    encoder: None,
                    use_paint_over_quality: Some(false),
                    ten_bit: Some(true),
                    chroma_444: Some(false),
                },
            ],
        }
    }

    /// Parses and validates a preset catalog from raw JSON bytes.
    ///
    /// Fails with [`PresetError::FileTooLarge`] when `bytes.len() > MAX_PRESET_FILE_BYTES`,
    /// [`PresetError::UnsupportedVersion`] when `version != 1`, [`PresetError::TooManyPresets`]
    /// when more than [`MAX_PRESETS`] entries are present, or an identifier/label error when an
    /// entry violates catalog constraints.
    pub fn from_json_bytes(bytes: &[u8]) -> Result<Self, PresetError> {
        if bytes.len() > MAX_PRESET_FILE_BYTES {
            return Err(PresetError::FileTooLarge {
                limit: MAX_PRESET_FILE_BYTES,
            });
        }
        let catalog: Self = serde_json::from_slice(bytes)?;
        catalog.validate()?;
        Ok(catalog)
    }

    /// Loads and validates a preset catalog from `path` using a bounded read.
    ///
    /// Both the initial file metadata length and a capped [`Read::take`] read enforce
    /// [`MAX_PRESET_FILE_BYTES`] so oversized or growing files cannot exhaust memory.
    pub fn load_file(path: &Path) -> Result<Self, PresetError> {
        let limit_u64 = u64::try_from(MAX_PRESET_FILE_BYTES).unwrap_or(u64::MAX);
        let file = File::open(path)?;
        if let Ok(meta) = file.metadata()
            && meta.len() > limit_u64
        {
            return Err(PresetError::FileTooLarge {
                limit: MAX_PRESET_FILE_BYTES,
            });
        }
        let mut buf = Vec::new();
        file.take(limit_u64.saturating_add(1))
            .read_to_end(&mut buf)?;
        Self::from_json_bytes(&buf)
    }

    /// Looks up a preset by its identifier.
    pub fn find(&self, id: &str) -> Option<&QualityPreset> {
        self.presets.iter().find(|preset| preset.id == id)
    }

    /// Validates schema version, preset count, identifier uniqueness, and label bounds.
    pub fn validate(&self) -> Result<(), PresetError> {
        if self.version != PRESET_CATALOG_VERSION {
            return Err(PresetError::UnsupportedVersion {
                found: self.version,
                expected: PRESET_CATALOG_VERSION,
            });
        }
        if self.presets.len() > MAX_PRESETS {
            return Err(PresetError::TooManyPresets {
                count: self.presets.len(),
                max: MAX_PRESETS,
            });
        }
        let mut seen = HashSet::with_capacity(self.presets.len());
        for preset in &self.presets {
            if !is_valid_preset_id(&preset.id) {
                return Err(PresetError::InvalidId {
                    id: preset.id.clone(),
                });
            }
            if !seen.insert(preset.id.as_str()) {
                return Err(PresetError::DuplicateId {
                    id: preset.id.clone(),
                });
            }
            let trimmed_label = preset.label.trim();
            if trimmed_label.is_empty() || trimmed_label.chars().count() > MAX_PRESET_LABEL_LEN {
                return Err(PresetError::InvalidLabel {
                    id: preset.id.clone(),
                });
            }
        }
        Ok(())
    }
}

fn is_valid_preset_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_PRESET_ID_LEN
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placeholder_catalog_is_valid_and_contains_expected_ids() {
        let catalog = PresetCatalog::placeholders();
        catalog.validate().expect("placeholders must validate");
        assert_eq!(catalog.version, PRESET_CATALOG_VERSION);
        assert_eq!(catalog.presets.len(), 4);
        assert!(catalog.find("placeholder_crisp").is_some());
        assert!(catalog.find("placeholder_balanced").is_some());
        assert!(catalog.find("placeholder_low_bandwidth").is_some());
        assert!(catalog.find("placeholder_cinema").is_some());

        let json = serde_json::to_vec(&catalog).expect("serialize placeholders");
        let parsed = PresetCatalog::from_json_bytes(&json).expect("parse placeholders");
        assert_eq!(parsed, catalog);
    }

    #[test]
    fn a_built_in_preset_is_named_in_the_language_shown_and_an_operators_as_written() {
        let german = Translator::new(Locale::De);
        for preset in PresetCatalog::placeholders().presets {
            let english = (preset.label.as_str(), preset.summary.as_str());
            assert_eq!(preset.words(Translator::new(Locale::En)), english);
            let (label, summary) = preset.words(german);
            assert_ne!(label, english.0, "{}", preset.id);
            assert_ne!(summary, english.1, "{}", preset.id);
            let theirs = QualityPreset {
                label: "Balanced, for the lab".to_owned(),
                ..preset.clone()
            };
            assert_eq!(theirs.words(german), ("Balanced, for the lab", summary));
        }
    }

    #[test]
    fn valid_custom_json_parses_cleanly() {
        let raw = br#"{
            "version": 1,
            "presets": [
                {
                    "id": "studio-hdr_1",
                    "label": "Studio HDR",
                    "summary": "High bitrate 10-bit profile.",
                    "video_bitrate_kbps": 18000,
                    "framerate": 60,
                    "crf": 18,
                    "encoder": "nvenc",
                    "use_paint_over_quality": false,
                    "ten_bit": true,
                    "chroma_444": false
                }
            ]
        }"#;
        let catalog = PresetCatalog::from_json_bytes(raw).expect("valid JSON must parse");
        assert_eq!(catalog.presets.len(), 1);
        let preset = catalog.find("studio-hdr_1").expect("preset lookup");
        assert_eq!(preset.encoder.as_deref(), Some("nvenc"));
        assert_eq!(preset.ten_bit, Some(true));
    }

    #[test]
    fn rejects_oversized_byte_payload() {
        let oversized = vec![b' '; MAX_PRESET_FILE_BYTES + 1];
        let err = PresetCatalog::from_json_bytes(&oversized).expect_err("must reject oversized");
        assert!(matches!(
            err,
            PresetError::FileTooLarge {
                limit: MAX_PRESET_FILE_BYTES
            }
        ));
    }

    #[test]
    fn rejects_too_many_presets() {
        let mut presets = Vec::with_capacity(MAX_PRESETS + 1);
        for index in 0..=MAX_PRESETS {
            presets.push(QualityPreset {
                id: format!("preset_{index}"),
                label: format!("Preset {index}"),
                summary: "Test entry.".to_string(),
                video_bitrate_kbps: None,
                framerate: None,
                crf: None,
                encoder: None,
                use_paint_over_quality: None,
                ten_bit: None,
                chroma_444: None,
            });
        }
        let raw = serde_json::to_vec(&PresetCatalog {
            version: PRESET_CATALOG_VERSION,
            presets,
        })
        .expect("serialize catalog");
        let err = PresetCatalog::from_json_bytes(&raw).expect_err("must reject > MAX_PRESETS");
        assert!(matches!(
            err,
            PresetError::TooManyPresets {
                count,
                max: MAX_PRESETS
            } if count == MAX_PRESETS + 1
        ));
    }

    #[test]
    fn rejects_duplicate_preset_ids() {
        let raw = br#"{
            "version": 1,
            "presets": [
                { "id": "fast", "label": "Fast A", "summary": "First." },
                { "id": "fast", "label": "Fast B", "summary": "Second." }
            ]
        }"#;
        let err = PresetCatalog::from_json_bytes(raw).expect_err("must reject duplicate id");
        assert!(matches!(err, PresetError::DuplicateId { ref id } if id == "fast"));
    }

    #[test]
    fn rejects_invalid_preset_ids_and_labels() {
        let long_id = "a".repeat(MAX_PRESET_ID_LEN + 1);
        for bad_id in ["", "has space", "bad/slash", "dot.id", long_id.as_str()] {
            let raw = serde_json::json!({
                "version": 1,
                "presets": [{ "id": bad_id, "label": "Valid", "summary": "Ok." }]
            })
            .to_string();
            let err =
                PresetCatalog::from_json_bytes(raw.as_bytes()).expect_err("must reject bad id");
            assert!(matches!(err, PresetError::InvalidId { .. }));
        }

        let long_label = "L".repeat(MAX_PRESET_LABEL_LEN + 1);
        for bad_label in ["", "   ", long_label.as_str()] {
            let raw = serde_json::json!({
                "version": 1,
                "presets": [{ "id": "ok_id", "label": bad_label, "summary": "Ok." }]
            })
            .to_string();
            let err =
                PresetCatalog::from_json_bytes(raw.as_bytes()).expect_err("must reject bad label");
            assert!(matches!(err, PresetError::InvalidLabel { ref id } if id == "ok_id"));
        }
    }

    #[test]
    fn rejects_unsupported_schema_version() {
        for version in [0_u32, 2_u32] {
            let raw = serde_json::json!({
                "version": version,
                "presets": []
            })
            .to_string();
            let err =
                PresetCatalog::from_json_bytes(raw.as_bytes()).expect_err("must reject version");
            assert!(matches!(
                err,
                PresetError::UnsupportedVersion {
                    found,
                    expected: PRESET_CATALOG_VERSION
                } if found == version
            ));
        }
    }

    #[test]
    fn load_file_reads_valid_catalog_and_rejects_oversized_file() {
        let base =
            std::env::temp_dir().join(format!("selkies-ui-presets-test-{}", std::process::id()));
        std::fs::create_dir_all(&base).expect("create temp dir");

        let valid_path = base.join("valid.json");
        let valid_bytes =
            serde_json::to_vec(&PresetCatalog::placeholders()).expect("serialize placeholders");
        std::fs::write(&valid_path, &valid_bytes).expect("write valid catalog");
        let loaded = PresetCatalog::load_file(&valid_path).expect("load valid catalog");
        assert_eq!(loaded, PresetCatalog::placeholders());

        let big_path = base.join("oversized.json");
        std::fs::write(&big_path, vec![b'x'; MAX_PRESET_FILE_BYTES + 8])
            .expect("write oversized file");
        let err = PresetCatalog::load_file(&big_path).expect_err("reject oversized file");
        assert!(matches!(
            err,
            PresetError::FileTooLarge {
                limit: MAX_PRESET_FILE_BYTES
            }
        ));

        let _ = std::fs::remove_dir_all(&base);
    }
}
