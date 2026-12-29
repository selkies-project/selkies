/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Color primitives, WCAG 2.1 contrast math, and semantic theme palettes for every Selkies shell.
//!
//! Each built-in [`UiShellId`] defines both dark and light semantic palettes across four
//! [`Translucency`] tiers. [`Color::contrast_ratio`] implements the WCAG 2.1 relative-luminance
//! formula so both palette unit tests and the headless layout inspector verify text legibility
//! against painted surfaces deterministically.

use serde::{Deserialize, Serialize};

use crate::contract::UiShellId;

/// Straight-alpha 8-bit sRGB color shared by the CPU rasterizer, GPU display list, and inspector.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq, Serialize, Deserialize)]
pub struct Color {
    /// Red channel in `0..=255`.
    pub r: u8,
    /// Green channel in `0..=255`.
    pub g: u8,
    /// Blue channel in `0..=255`.
    pub b: u8,
    /// Alpha channel in `0..=255` (`0` is fully transparent, `255` is fully opaque).
    pub a: u8,
}

impl Color {
    /// Fully transparent black.
    pub const TRANSPARENT: Self = Self::rgba(0, 0, 0, 0);
    /// Opaque black (`#000000`).
    pub const BLACK: Self = Self::rgb(0, 0, 0);
    /// Opaque white (`#ffffff`).
    pub const WHITE: Self = Self::rgb(255, 255, 255);

    /// Constructs a color from red, green, blue, and alpha byte channels.
    pub const fn rgba(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }

    /// Constructs an opaque color from red, green, and blue byte channels.
    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b, a: 255 }
    }

    /// Constructs an opaque color from a packed `0xRRGGBB` hexadecimal literal.
    pub const fn hex(rgb: u32) -> Self {
        Self {
            r: ((rgb >> 16) & 0xff) as u8,
            g: ((rgb >> 8) & 0xff) as u8,
            b: (rgb & 0xff) as u8,
            a: 255,
        }
    }

    /// Returns a copy of this color with its alpha channel replaced by `a`.
    pub const fn with_alpha(self, a: u8) -> Self {
        Self { a, ..self }
    }

    /// Linearly interpolates each RGBA channel from `self` toward `other` by `t` in `[0.0, 1.0]`.
    pub fn lerp(self, other: Self, t: f32) -> Self {
        let k = t.clamp(0.0, 1.0);
        let inv = 1.0 - k;
        let mix = |a: u8, b: u8| -> u8 {
            (f32::from(a) * inv + f32::from(b) * k)
                .round()
                .clamp(0.0, 255.0) as u8
        };
        Self::rgba(
            mix(self.r, other.r),
            mix(self.g, other.g),
            mix(self.b, other.b),
            mix(self.a, other.a),
        )
    }

    /// Composites `self` over `dst` using standard Porter-Duff source-over blending in straight
    /// alpha space.
    pub fn blend_over(self, dst: Self) -> Self {
        if self.a == 255 {
            return self;
        }
        if self.a == 0 {
            return dst;
        }
        if dst.a == 255 {
            let sa = u32::from(self.a);
            let inv = 255 - sa;
            let r = (u32::from(self.r) * sa + u32::from(dst.r) * inv + 127) / 255;
            let g = (u32::from(self.g) * sa + u32::from(dst.g) * inv + 127) / 255;
            let b = (u32::from(self.b) * sa + u32::from(dst.b) * inv + 127) / 255;
            return Self::rgba(r as u8, g as u8, b as u8, 255);
        }

        let sa = f32::from(self.a) / 255.0;
        let da = f32::from(dst.a) / 255.0;
        let out_a = sa + da * (1.0 - sa);
        if out_a <= f32::EPSILON {
            return Self::TRANSPARENT;
        }
        let blend_ch = |sc: u8, dc: u8| -> u8 {
            let s = f32::from(sc) / 255.0;
            let d = f32::from(dc) / 255.0;
            let out = (s * sa + d * da * (1.0 - sa)) / out_a;
            (out * 255.0).round().clamp(0.0, 255.0) as u8
        };
        Self::rgba(
            blend_ch(self.r, dst.r),
            blend_ch(self.g, dst.g),
            blend_ch(self.b, dst.b),
            (out_a * 255.0).round().clamp(0.0, 255.0) as u8,
        )
    }

    /// Computes WCAG 2.1 relative luminance in `[0.0, 1.0]` from the sRGB color channels.
    pub fn relative_luminance(self) -> f32 {
        fn linearize(channel: u8) -> f32 {
            let s = f32::from(channel) / 255.0;
            if s <= 0.04045 {
                s / 12.92
            } else {
                ((s + 0.055) / 1.055).powf(2.4)
            }
        }
        0.2126 * linearize(self.r) + 0.7152 * linearize(self.g) + 0.0722 * linearize(self.b)
    }

    /// Computes the WCAG 2.1 contrast ratio between `self` (foreground) and `other` (background),
    /// returning a value in `[1.0, 21.0]`.
    ///
    /// When `self` is semi-transparent, it is composited over `other` before computing luminance so
    /// translucent foreground ink is evaluated accurately against its backing surface.
    pub fn contrast_ratio(self, other: Self) -> f32 {
        let fg = if self.a < 255 {
            self.blend_over(other)
        } else {
            self
        };
        let l1 = fg.relative_luminance();
        let l2 = other.relative_luminance();
        let (lighter, darker) = if l1 >= l2 { (l1, l2) } else { (l2, l1) };
        (lighter + 0.05) / (darker + 0.05)
    }
}

/// Overall luminance polarity for a shell palette.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThemeMode {
    /// Dark surfaces with high-contrast light ink.
    #[default]
    Dark,
    /// Light surfaces with high-contrast dark ink.
    Light,
}

/// Surface opacity tier governing glass panel translucency over the remote desktop stream.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[repr(u8)]
pub enum Translucency {
    /// Solid opaque panels (`255` alpha).
    Opaque = 0,
    /// Subtle translucency with strong backdrop separation (`240` alpha).
    Subtle = 1,
    /// Default balanced glass opacity (`218` alpha).
    #[default]
    Balanced = 2,
    /// Airy frosted glass allowing maximum remote desktop visibility (`192` alpha).
    Airy = 3,
}

impl Translucency {
    /// All four translucency tiers ordered from opaque to airy.
    pub const ALL: [Translucency; 4] = [
        Translucency::Opaque,
        Translucency::Subtle,
        Translucency::Balanced,
        Translucency::Airy,
    ];

    /// Returns the numeric tier level (`0..=3`).
    pub const fn level(self) -> u8 {
        self as u8
    }

    /// Returns the surface alpha byte (`0..=255`) corresponding to this tier.
    pub const fn glass_alpha(self) -> u8 {
        match self {
            Translucency::Opaque => 255,
            Translucency::Subtle => 240,
            Translucency::Balanced => 218,
            Translucency::Airy => 192,
        }
    }

    /// Returns the normalized surface opacity in `0.0..=1.0`.
    pub fn glass_alpha_f32(self) -> f32 {
        f32::from(self.glass_alpha()) / 255.0
    }
}

/// Complete semantic color palette shared by every shell widget and overlay surface.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ShellPalette {
    /// Base backdrop canvas behind panels and modal sheets.
    pub bg_canvas: Color,
    /// Primary elevated container surface.
    pub surface_1: Color,
    /// Secondary nested card or control surface.
    pub surface_2: Color,
    /// Tertiary active or recessed control surface.
    pub surface_3: Color,
    /// Subtle structural hairline border.
    pub border_subtle: Color,
    /// Emphasized border for active panels and interactive focus edges.
    pub border_strong: Color,
    /// Primary headline and body ink.
    pub text_primary: Color,
    /// Secondary label and metadata ink.
    pub text_secondary: Color,
    /// Muted caption and hint ink (still WCAG AA compliant against every surface).
    pub text_muted: Color,
    /// Primary shell brand accent color.
    pub accent: Color,
    /// Soft translucent accent wash for selected chips, active tabs, and badges.
    pub accent_soft: Color,
    /// Semantic healthy / connected / positive state color.
    pub success: Color,
    /// Semantic degraded / caution state color.
    pub warning: Color,
    /// Semantic error / recording / destructive state color.
    pub danger: Color,
    /// High-visibility keyboard and gamepad focus ring color.
    pub focus_halo: Color,
    /// Active panel alpha byte derived from [`Translucency`].
    pub glass_alpha: u8,
}

impl ShellPalette {
    /// Builds the authentic semantic palette for `shell`, `mode`, and `translucency`.
    ///
    /// Every returned palette satisfies WCAG 2.1 AA contrast (`>= 4.5` for normal text on all
    /// surfaces and `>= 3.0` for UI status and accent ink).
    pub const fn for_shell(shell: UiShellId, mode: ThemeMode, translucency: Translucency) -> Self {
        let ga = translucency.glass_alpha();
        let s2_alpha = if ga >= 245 { 255 } else { ga + 10 };
        let s3_alpha = if ga >= 237 { 255 } else { ga + 18 };

        match (shell, mode) {
            // Tactile: Warm Obsidian & Smoked Ceramic (dark) / Porcelain (light).
            (UiShellId::Tactile, ThemeMode::Dark) => Self {
                bg_canvas: Color::hex(0x121011),
                surface_1: Color::hex(0x1b1719).with_alpha(ga),
                surface_2: Color::hex(0x241f22).with_alpha(s2_alpha),
                surface_3: Color::hex(0x2f282c).with_alpha(s3_alpha),
                border_subtle: Color::rgba(244, 232, 236, 40),
                border_strong: Color::rgba(244, 232, 236, 86),
                text_primary: Color::hex(0xfaf4f6),
                text_secondary: Color::hex(0xd6c7cd),
                text_muted: Color::hex(0xb9a6ae),
                accent: Color::hex(0xf44d85),
                accent_soft: Color::rgba(244, 77, 133, 52),
                success: Color::hex(0x38d39f),
                warning: Color::hex(0xf5a642),
                danger: Color::hex(0xff6b7a),
                focus_halo: Color::hex(0xf44d85),
                glass_alpha: ga,
            },
            (UiShellId::Tactile, ThemeMode::Light) => Self {
                bg_canvas: Color::hex(0xede6df),
                surface_1: Color::hex(0xf8f4f0).with_alpha(ga),
                surface_2: Color::hex(0xefe9e2).with_alpha(s2_alpha),
                surface_3: Color::hex(0xe5ddd4).with_alpha(s3_alpha),
                border_subtle: Color::rgba(42, 33, 37, 38),
                border_strong: Color::rgba(42, 33, 37, 84),
                text_primary: Color::hex(0x1c1619),
                text_secondary: Color::hex(0x453a3f),
                text_muted: Color::hex(0x5a4c52),
                accent: Color::hex(0xc21d56),
                accent_soft: Color::rgba(194, 29, 86, 38),
                success: Color::hex(0x0d7452),
                warning: Color::hex(0x945005),
                danger: Color::hex(0xb52228),
                focus_halo: Color::hex(0xc21d56),
                glass_alpha: ga,
            },

            // Aura: Scandinavian Midnight Glass & Iridescent Pearl (dark) / Daylight Frost (light).
            (UiShellId::Aura, ThemeMode::Dark) => Self {
                bg_canvas: Color::hex(0x0f131d),
                surface_1: Color::hex(0x161c2a).with_alpha(ga),
                surface_2: Color::hex(0x1e2638).with_alpha(s2_alpha),
                surface_3: Color::hex(0x273147).with_alpha(s3_alpha),
                border_subtle: Color::rgba(194, 176, 248, 44),
                border_strong: Color::rgba(243, 164, 207, 90),
                text_primary: Color::hex(0xf7f9fd),
                text_secondary: Color::hex(0xc9d2e6),
                text_muted: Color::hex(0xabb8d2),
                accent: Color::hex(0xf3a4cf),
                accent_soft: Color::rgba(194, 176, 248, 52),
                success: Color::hex(0x89e3e8),
                warning: Color::hex(0xf7c96e),
                danger: Color::hex(0xff7a90),
                focus_halo: Color::hex(0xc2b0f8),
                glass_alpha: ga,
            },
            (UiShellId::Aura, ThemeMode::Light) => Self {
                bg_canvas: Color::hex(0xe8eef8),
                surface_1: Color::hex(0xf4f7fc).with_alpha(ga),
                surface_2: Color::hex(0xeaeff9).with_alpha(s2_alpha),
                surface_3: Color::hex(0xdfe6f4).with_alpha(s3_alpha),
                border_subtle: Color::rgba(28, 40, 68, 36),
                border_strong: Color::rgba(28, 40, 68, 82),
                text_primary: Color::hex(0x10182b),
                text_secondary: Color::hex(0x364463),
                text_muted: Color::hex(0x495878),
                accent: Color::hex(0xa62670),
                accent_soft: Color::rgba(109, 74, 214, 36),
                success: Color::hex(0x0c707e),
                warning: Color::hex(0x905406),
                danger: Color::hex(0xb52240),
                focus_halo: Color::hex(0x633fd1),
                glass_alpha: ga,
            },

            // Vector01: Anodized Carbon & Phosphor Telemetry (dark) / Technical Slate (light).
            (UiShellId::Vector01, ThemeMode::Dark) => Self {
                bg_canvas: Color::hex(0x0a0c10),
                surface_1: Color::hex(0x11161f).with_alpha(ga),
                surface_2: Color::hex(0x161c26).with_alpha(s2_alpha),
                surface_3: Color::hex(0x1f2836).with_alpha(s3_alpha),
                border_subtle: Color::rgba(0, 229, 255, 44),
                border_strong: Color::rgba(0, 229, 255, 96),
                text_primary: Color::hex(0xeef6fc),
                text_secondary: Color::hex(0xbcd0e0),
                text_muted: Color::hex(0x9db5c9),
                accent: Color::hex(0x00e5ff),
                accent_soft: Color::rgba(0, 229, 255, 44),
                success: Color::hex(0x22e58b),
                warning: Color::hex(0xf59e0b),
                danger: Color::hex(0xec4899),
                focus_halo: Color::hex(0x00e5ff),
                glass_alpha: ga,
            },
            (UiShellId::Vector01, ThemeMode::Light) => Self {
                bg_canvas: Color::hex(0xe2e8f0),
                surface_1: Color::hex(0xf1f5f9).with_alpha(ga),
                surface_2: Color::hex(0xe7edf5).with_alpha(s2_alpha),
                surface_3: Color::hex(0xdbe3ee).with_alpha(s3_alpha),
                border_subtle: Color::rgba(15, 23, 42, 40),
                border_strong: Color::rgba(15, 23, 42, 88),
                text_primary: Color::hex(0x0f172a),
                text_secondary: Color::hex(0x314056),
                text_muted: Color::hex(0x45556c),
                accent: Color::hex(0x036682),
                accent_soft: Color::rgba(3, 102, 130, 36),
                success: Color::hex(0x0a7044),
                warning: Color::hex(0x924d04),
                danger: Color::hex(0xb41b66),
                focus_halo: Color::hex(0x036682),
                glass_alpha: ga,
            },

            // Pulse: Kinetic Obsidian Console (dark) / Crisp Frost (light).
            (UiShellId::Pulse, ThemeMode::Dark) => Self {
                bg_canvas: Color::hex(0x080a10),
                surface_1: Color::hex(0x111522).with_alpha(ga),
                surface_2: Color::hex(0x181e30).with_alpha(s2_alpha),
                surface_3: Color::hex(0x212940).with_alpha(s3_alpha),
                border_subtle: Color::rgba(139, 92, 246, 52),
                border_strong: Color::rgba(236, 72, 153, 98),
                text_primary: Color::hex(0xf5f7ff),
                text_secondary: Color::hex(0xc6cfe8),
                text_muted: Color::hex(0xa7b4d4),
                accent: Color::hex(0xec4899),
                accent_soft: Color::rgba(139, 92, 246, 56),
                success: Color::hex(0x10b981),
                warning: Color::hex(0xf5b82e),
                danger: Color::hex(0xff647c),
                focus_halo: Color::hex(0x22d3ee),
                glass_alpha: ga,
            },
            (UiShellId::Pulse, ThemeMode::Light) => Self {
                bg_canvas: Color::hex(0xeaeef7),
                surface_1: Color::hex(0xf6f8fd).with_alpha(ga),
                surface_2: Color::hex(0xecf0fa).with_alpha(s2_alpha),
                surface_3: Color::hex(0xe1e7f5).with_alpha(s3_alpha),
                border_subtle: Color::rgba(24, 30, 52, 38),
                border_strong: Color::rgba(109, 40, 217, 82),
                text_primary: Color::hex(0x0d1224),
                text_secondary: Color::hex(0x343e5e),
                text_muted: Color::hex(0x475276),
                accent: Color::hex(0xba1668),
                accent_soft: Color::rgba(109, 40, 217, 36),
                success: Color::hex(0x046e4b),
                warning: Color::hex(0x925205),
                danger: Color::hex(0xba1c3b),
                focus_halo: Color::hex(0x0d708c),
                glass_alpha: ga,
            },

            // Classic: Legacy Sidebar Slate & Rose (dark) / Clean White (light).
            (UiShellId::Classic, ThemeMode::Dark) => Self {
                bg_canvas: Color::hex(0x12161d),
                surface_1: Color::hex(0x181d26).with_alpha(ga),
                surface_2: Color::hex(0x1f2530).with_alpha(s2_alpha),
                surface_3: Color::hex(0x2a3240).with_alpha(s3_alpha),
                border_subtle: Color::hex(0x2b3441),
                border_strong: Color::hex(0x6e7b94),
                text_primary: Color::hex(0xe6ebf3),
                text_secondary: Color::hex(0xc8d1e0),
                text_muted: Color::hex(0xaeb9c9),
                accent: Color::hex(0xec4899),
                accent_soft: Color::rgba(236, 72, 153, 38),
                success: Color::hex(0x18b818),
                warning: Color::hex(0xfab219),
                danger: Color::hex(0xf87171),
                focus_halo: Color::hex(0xf472b6),
                glass_alpha: ga,
            },
            (UiShellId::Classic, ThemeMode::Light) => Self {
                bg_canvas: Color::hex(0xeceef3),
                surface_1: Color::hex(0xffffff).with_alpha(ga),
                surface_2: Color::hex(0xf6f7f9).with_alpha(s2_alpha),
                surface_3: Color::hex(0xeceef3).with_alpha(s3_alpha),
                border_subtle: Color::hex(0xdfe2ea),
                border_strong: Color::hex(0x7a8496),
                text_primary: Color::hex(0x23272f),
                text_secondary: Color::hex(0x434b5c),
                text_muted: Color::hex(0x525b6e),
                accent: Color::hex(0xa82a69),
                accent_soft: Color::rgba(168, 42, 105, 28),
                success: Color::hex(0x0a7d0a),
                warning: Color::hex(0x9a6400),
                danger: Color::hex(0xb91c1c),
                focus_halo: Color::hex(0xa82a69),
                glass_alpha: ga,
            },
        }
    }

    /// Returns [`Self::glass_alpha`] normalized to `0.0..=1.0`.
    pub fn glass_alpha_f32(&self) -> f32 {
        f32::from(self.glass_alpha) / 255.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn color_contrast_and_blending_match_wcag_bounds() {
        let bw = Color::WHITE.contrast_ratio(Color::BLACK);
        assert!((bw - 21.0).abs() < 0.01, "expected 21.0, got {bw}");

        let same = Color::hex(0x336699).contrast_ratio(Color::hex(0x336699));
        assert!((same - 1.0).abs() < 0.001);

        let semi_white = Color::rgba(255, 255, 255, 128);
        let blended = semi_white.blend_over(Color::BLACK);
        assert_eq!(blended.a, 255);
        assert!((i16::from(blended.r) - 128).abs() <= 1);
        assert_eq!(
            Color::TRANSPARENT.blend_over(Color::hex(0x123456)),
            Color::hex(0x123456)
        );
        assert_eq!(
            Color::hex(0xabcdef).blend_over(Color::BLACK),
            Color::hex(0xabcdef)
        );
    }

    #[test]
    fn all_shell_palettes_pass_wcag_aa_across_modes_and_translucency() {
        for shell in UiShellId::ALL {
            for mode in [ThemeMode::Dark, ThemeMode::Light] {
                for tier in Translucency::ALL {
                    let p = ShellPalette::for_shell(shell, mode, tier);
                    let surfaces = [
                        ("bg_canvas", p.bg_canvas),
                        ("surface_1", p.surface_1.blend_over(p.bg_canvas)),
                        ("surface_2", p.surface_2.blend_over(p.bg_canvas)),
                        ("surface_3", p.surface_3.blend_over(p.bg_canvas)),
                    ];

                    for (surface_name, bg) in surfaces {
                        for (text_name, fg) in [
                            ("text_primary", p.text_primary),
                            ("text_secondary", p.text_secondary),
                            ("text_muted", p.text_muted),
                        ] {
                            let ratio = fg.contrast_ratio(bg);
                            assert!(
                                ratio >= 4.5,
                                "{shell:?}/{mode:?}/{tier:?}: {text_name} on {surface_name} contrast {ratio:.2} < 4.5"
                            );
                        }

                        for (ui_name, fg) in [
                            ("accent", p.accent),
                            ("success", p.success),
                            ("warning", p.warning),
                            ("danger", p.danger),
                            ("focus_halo", p.focus_halo),
                        ] {
                            let ratio = fg.contrast_ratio(bg);
                            assert!(
                                ratio >= 3.0,
                                "{shell:?}/{mode:?}/{tier:?}: {ui_name} on {surface_name} contrast {ratio:.2} < 3.0"
                            );
                        }
                    }
                }
            }
        }
    }
}
