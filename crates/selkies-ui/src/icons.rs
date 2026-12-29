/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Verified Phosphor Regular vector UI icon codepoints (`ui`) and PromptFont gamepad/keyboard
//! prompt codepoints (`prompt`).
//!
//! Every constant in this module is checked against the vendored `Phosphor.ttf` and
//! `PromptFont.ttf` character maps and rasterized in unit tests so missing glyphs can never slip
//! into a shell.

/// Verified Phosphor Regular UI icon glyphs rendered with [`crate::font::Face::Icons`].
pub mod ui {
    /// Video camera icon (`video-camera`).
    pub const VIDEO: &str = "\u{E4DA}";
    /// Disabled video camera icon (`video-camera-slash`).
    pub const VIDEO_SLASH: &str = "\u{E4DC}";
    /// High-volume speaker icon (`speaker-high`).
    pub const SPEAKER: &str = "\u{E44A}";
    /// Muted speaker icon (`speaker-slash`).
    pub const SPEAKER_SLASH: &str = "\u{E45A}";
    /// Active microphone icon (`microphone`).
    pub const MIC: &str = "\u{E326}";
    /// Muted microphone icon (`microphone-slash`).
    pub const MIC_SLASH: &str = "\u{E328}";
    /// Still camera / webcam icon (`camera`).
    pub const CAMERA: &str = "\u{E10E}";
    /// A camera on its stand (`webcam`).
    pub const WEBCAM: &str = "\u{E9B2}";
    /// Piano keys (`piano-keys`).
    pub const PIANO: &str = "\u{E9C8}";
    /// Two sheets (`copy`).
    pub const COPY: &str = "\u{E1CA}";
    /// Game controller icon (`game-controller`).
    pub const GAMEPAD: &str = "\u{E26E}";
    /// Desktop display monitor icon (`monitor`).
    pub const MONITOR: &str = "\u{E32E}";
    /// Horizontal adjustment sliders icon (`sliders-horizontal`).
    pub const SLIDERS: &str = "\u{E434}";
    /// Recording dot icon (`record`).
    pub const RECORD: &str = "\u{E3EE}";
    /// Playback start icon (`play`).
    pub const PLAY: &str = "\u{E3D0}";
    /// Playback pause icon (`pause`).
    pub const PAUSE: &str = "\u{E39E}";
    /// Playback stop icon (`stop`).
    pub const STOP: &str = "\u{E46C}";
    /// Previous track / step back icon (`skip-back`).
    pub const SKIP_BACK: &str = "\u{E5A4}";
    /// Next track / step forward icon (`skip-forward`).
    pub const SKIP_FWD: &str = "\u{E5A6}";
    /// Close / dismiss cross icon (`x`).
    pub const CLOSE: &str = "\u{E4F6}";
    /// A minus.
    pub const MINUS: &str = "\u{E32A}";
    /// An arrow into a tray.
    pub const DOWNLOAD: &str = "\u{E20C}";
    /// An arrow out of a tray.
    pub const UPLOAD: &str = "\u{E4C0}";
    /// A sheet of paper.
    pub const FILE: &str = "\u{E230}";
    /// A pencil.
    pub const PENCIL: &str = "\u{E3B4}";
    /// A bin.
    pub const TRASH: &str = "\u{E4A6}";
    /// Checkmark icon (`check`).
    pub const CHECK: &str = "\u{E182}";
    /// Circled checkmark icon (`check-circle`).
    pub const CHECK_CIRCLE: &str = "\u{E184}";
    /// Padlock icon (`lock`).
    pub const LOCK: &str = "\u{E2FA}";
    /// Security shield icon (`shield`).
    pub const SHIELD: &str = "\u{E40A}";
    /// Light mode sun icon (`sun`).
    pub const SUN: &str = "\u{E472}";
    /// Dark mode moon icon (`moon`).
    pub const MOON: &str = "\u{E330}";
    /// Stacked layers / shell selector icon (`stack`).
    pub const LAYERS: &str = "\u{E466}";
    /// Magnifying glass search icon (`magnifying-glass`).
    pub const SEARCH: &str = "\u{E30C}";
    /// Folder / file transfer icon (`folder`).
    pub const FOLDER: &str = "\u{E24A}";
    /// Four-square grid layout icon (`squares-four`).
    pub const GRID: &str = "\u{E464}";
    /// List layout icon (`list`).
    pub const LIST: &str = "\u{E2F0}";
    /// Network share icon (`share-network`).
    pub const SHARE: &str = "\u{E408}";
    /// Connected users / viewers icon (`users`).
    pub const USERS: &str = "\u{E4D6}";
    /// QR code pairing icon (`qr-code`).
    pub const QR: &str = "\u{E3E6}";
    /// Wireless signal icon (`wifi-high`).
    pub const WIFI: &str = "\u{E4EA}";
    /// Processor / hardware icon (`cpu`).
    pub const CPU: &str = "\u{E610}";
    /// Telemetry pulse / activity waveform icon (`pulse`).
    pub const ACTIVITY: &str = "\u{E000}";
    /// On-screen keyboard icon (`keyboard`).
    pub const KEYBOARD: &str = "\u{E2D8}";
    /// Touch gesture tap icon (`hand-tap`).
    pub const HAND_TAP: &str = "\u{EC90}";
    /// Enter fullscreen corners icon (`corners-out`).
    pub const FULLSCREEN: &str = "\u{E1D0}";
    /// Exit fullscreen corners icon (`corners-in`).
    pub const EXIT_FULLSCREEN: &str = "\u{E1CE}";
    /// Command terminal icon (`terminal`).
    pub const TERMINAL: &str = "\u{E47E}";
    /// Preset / smart sparkle icon (`sparkle`).
    pub const SPARKLE: &str = "\u{E6A2}";
    /// Power / disconnect icon (`power`).
    pub const POWER: &str = "\u{E3DA}";
    /// Settings gear icon (`gear`).
    pub const GEAR: &str = "\u{E270}";
    /// Right chevron icon (`caret-right`).
    pub const CHEVRON_RIGHT: &str = "\u{E13A}";
    /// Down chevron icon (`caret-down`).
    pub const CHEVRON_DOWN: &str = "\u{E136}";
    /// Left chevron icon (`caret-left`).
    pub const CHEVRON_LEFT: &str = "\u{E138}";
    /// Visibility / viewer eye icon (`eye`).
    pub const EYE: &str = "\u{E220}";
    /// Clipboard sync icon (`clipboard`).
    pub const CLIPBOARD: &str = "\u{E196}";
    /// Remote printer icon (`printer`).
    pub const PRINTER: &str = "\u{E3DC}";
    /// Connection plug icon (`plug`).
    pub const PLUG: &str = "\u{E946}";
    /// Informational circle icon (`info`).
    pub const INFO: &str = "\u{E2CE}";
    /// Caution warning triangle icon (`warning`).
    pub const WARNING: &str = "\u{E4E0}";
    /// Overflow three-dots icon (`dots-three`).
    pub const DOTS: &str = "\u{E1FE}";
    /// Back navigation left arrow icon (`arrow-left`).
    pub const ARROW_LEFT: &str = "\u{E058}";
    /// Shuffle icon (`shuffle`).
    pub const SHUFFLE: &str = "\u{E422}";
    /// Repeat / loop icon (`repeat`).
    pub const REPEAT: &str = "\u{E3F6}";
    /// Advanced tools wrench icon (`wrench`).
    pub const WRENCH: &str = "\u{E5D4}";
    /// Theme color palette icon (`palette`).
    pub const PALETTE: &str = "\u{E6C8}";

    /// Complete catalog of every Phosphor icon constant for automated font-map verification.
    pub const ALL: &[(&str, &str)] = &[
        ("VIDEO", VIDEO),
        ("VIDEO_SLASH", VIDEO_SLASH),
        ("SPEAKER", SPEAKER),
        ("SPEAKER_SLASH", SPEAKER_SLASH),
        ("MIC", MIC),
        ("MIC_SLASH", MIC_SLASH),
        ("CAMERA", CAMERA),
        ("WEBCAM", WEBCAM),
        ("PIANO", PIANO),
        ("COPY", COPY),
        ("GAMEPAD", GAMEPAD),
        ("MONITOR", MONITOR),
        ("SLIDERS", SLIDERS),
        ("RECORD", RECORD),
        ("PLAY", PLAY),
        ("PAUSE", PAUSE),
        ("STOP", STOP),
        ("SKIP_BACK", SKIP_BACK),
        ("SKIP_FWD", SKIP_FWD),
        ("CLOSE", CLOSE),
        ("CHECK", CHECK),
        ("CHECK_CIRCLE", CHECK_CIRCLE),
        ("LOCK", LOCK),
        ("SHIELD", SHIELD),
        ("SUN", SUN),
        ("MOON", MOON),
        ("LAYERS", LAYERS),
        ("SEARCH", SEARCH),
        ("FOLDER", FOLDER),
        ("GRID", GRID),
        ("LIST", LIST),
        ("SHARE", SHARE),
        ("USERS", USERS),
        ("QR", QR),
        ("WIFI", WIFI),
        ("CPU", CPU),
        ("ACTIVITY", ACTIVITY),
        ("KEYBOARD", KEYBOARD),
        ("HAND_TAP", HAND_TAP),
        ("FULLSCREEN", FULLSCREEN),
        ("EXIT_FULLSCREEN", EXIT_FULLSCREEN),
        ("TERMINAL", TERMINAL),
        ("SPARKLE", SPARKLE),
        ("POWER", POWER),
        ("GEAR", GEAR),
        ("CHEVRON_RIGHT", CHEVRON_RIGHT),
        ("CHEVRON_DOWN", CHEVRON_DOWN),
        ("CHEVRON_LEFT", CHEVRON_LEFT),
        ("EYE", EYE),
        ("CLIPBOARD", CLIPBOARD),
        ("PRINTER", PRINTER),
        ("PLUG", PLUG),
        ("INFO", INFO),
        ("WARNING", WARNING),
        ("DOTS", DOTS),
        ("ARROW_LEFT", ARROW_LEFT),
        ("SHUFFLE", SHUFFLE),
        ("REPEAT", REPEAT),
        ("WRENCH", WRENCH),
        ("PALETTE", PALETTE),
    ];
}

/// Verified PromptFont console gamepad and keyboard prompt glyphs rendered with
/// [`crate::font::Face::Prompts`].
pub mod prompt {
    /// South / A confirm face button glyph.
    pub const A: &str = "\u{21D3}";
    /// East / B cancel face button glyph.
    pub const B: &str = "\u{21D2}";
    /// West / X action face button glyph.
    pub const X: &str = "\u{21D0}";
    /// North / Y secondary face button glyph.
    pub const Y: &str = "\u{21D1}";
    /// Left shoulder bumper (`LB`) glyph.
    pub const LB: &str = "\u{2198}";
    /// Right shoulder bumper (`RB`) glyph.
    pub const RB: &str = "\u{2199}";
    /// Left analog trigger (`LT`) glyph.
    pub const LT: &str = "\u{2196}";
    /// Right analog trigger (`RT`) glyph.
    pub const RT: &str = "\u{2197}";
    /// Four-way directional pad glyph.
    pub const DPAD: &str = "\u{21CE}";
    /// Left analog thumbstick glyph.
    pub const L_STICK: &str = "\u{21DA}";
    /// Right analog thumbstick glyph.
    pub const R_STICK: &str = "\u{21DB}";
    /// Start / menu button glyph.
    pub const START: &str = "\u{21F8}";
    /// Select / view button glyph.
    pub const SELECT: &str = "\u{21F7}";
    /// Guide / home button glyph.
    pub const HOME: &str = "\u{21F9}";
    /// Keyboard Enter / Return keycap glyph.
    pub const KEY_ENTER: &str = "\u{242E}";
    /// Keyboard Escape (`ESC`) keycap glyph.
    pub const KEY_ESC: &str = "\u{242F}";
    /// Keyboard Spacebar keycap glyph.
    pub const KEY_SPACE: &str = "\u{242D}";
    /// Keyboard Tab keycap glyph.
    pub const KEY_TAB: &str = "\u{242B}";
    /// Right mouse button prompt glyph.
    pub const MOUSE_RIGHT: &str = "\u{24F6}";

    /// Complete catalog of every PromptFont glyph constant for automated font-map verification.
    pub const ALL: &[(&str, &str)] = &[
        ("A", A),
        ("B", B),
        ("X", X),
        ("Y", Y),
        ("LB", LB),
        ("RB", RB),
        ("LT", LT),
        ("RT", RT),
        ("DPAD", DPAD),
        ("L_STICK", L_STICK),
        ("R_STICK", R_STICK),
        ("START", START),
        ("SELECT", SELECT),
        ("HOME", HOME),
        ("KEY_ENTER", KEY_ENTER),
        ("KEY_ESC", KEY_ESC),
        ("KEY_SPACE", KEY_SPACE),
        ("KEY_TAB", KEY_TAB),
        ("MOUSE_RIGHT", MOUSE_RIGHT),
    ];
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bundled::Bundled;
    use crate::font::{Face, mark, rasterize};

    #[test]
    fn every_phosphor_ui_icon_exists_and_rasterizes_non_empty() {
        assert_eq!(ui::ALL.len(), 60);
        for &(name, glyph_str) in ui::ALL {
            let mut chars = glyph_str.chars();
            let ch = chars.next().expect("non-empty icon string");
            assert!(chars.next().is_none(), "ui::{name} must be a single char");
            assert!(
                Bundled::default().has(Face::Icons, ch),
                "ui::{name} (U+{:04X}) is not in Phosphor.ttf (assets/fonts/README.md)",
                u32::from(ch)
            );
            let bmp = rasterize(Face::Icons, 24.0, &mark(glyph_str));
            assert!(
                bmp.width > 0 && bmp.height > 0 && bmp.alpha.iter().any(|&a| a > 0),
                "ui::{name} (U+{:04X}) rasterized empty bitmap",
                u32::from(ch)
            );
        }
    }

    #[test]
    fn every_prompt_font_glyph_exists_and_rasterizes_non_empty() {
        assert_eq!(prompt::ALL.len(), 19);
        for &(name, glyph_str) in prompt::ALL {
            let mut chars = glyph_str.chars();
            let ch = chars.next().expect("non-empty prompt string");
            assert!(
                chars.next().is_none(),
                "prompt::{name} must be a single char"
            );
            assert!(
                Bundled::default().has(Face::Prompts, ch),
                "prompt::{name} (U+{:04X}) is not in PromptFont.ttf (assets/fonts/README.md)",
                u32::from(ch)
            );
            let bmp = rasterize(Face::Prompts, 24.0, &mark(glyph_str));
            assert!(
                bmp.width > 0 && bmp.height > 0 && bmp.alpha.iter().any(|&a| a > 0),
                "prompt::{name} (U+{:04X}) rasterized empty bitmap",
                u32::from(ch)
            );
        }
    }
}
