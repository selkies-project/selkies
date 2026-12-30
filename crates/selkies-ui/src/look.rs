/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! The five looks, as data: colors, corners, type, spacing, and how the few parts that differ are
//! drawn. Where the parts of the interface go is [`crate::arrange`]'s.

use crate::contract::UiShellId;
use crate::font::Face;
use crate::input::DisplayMetrics;
use crate::state::UiState;
use crate::theme::{Color, ShellPalette, ThemeMode, Translucency};

/// How what is picked, on, or pressed is told from the rest.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Picked {
    /// Filled with the look's gradient.
    Filled,
    /// Tinted, with its edge and its words in the look's color.
    Tinted,
}

/// How a slider is drawn.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Track {
    /// A thick bar with a line at its end.
    Bar,
    /// A thin line with a round thumb.
    Line,
}

/// How a card is set off from the panel it is on.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Cards {
    /// Its own surface with an edge.
    Framed,
    /// Its title alone, over rows that have a frame each.
    Headed,
}

/// How solid the panels of each grade are, in percent, from the solid one.
const GRADES: [u8; 4] = [100, 88, 76, 64];

/// How solid the panels are at a grade, in percent.
pub const fn clear_percent(level: u8) -> u8 {
    GRADES[if level > 3 { 0 } else { level as usize }]
}

/// The grade of a percentage.
pub const fn grade_of(percent: u8) -> Translucency {
    match percent {
        95.. => Translucency::Opaque,
        83..=94 => Translucency::Subtle,
        71..=82 => Translucency::Balanced,
        _ => Translucency::Airy,
    }
}

/// The one of `inks` that reads best on `ground`.
pub fn best_ink(ground: Color, inks: [Color; 3]) -> Color {
    let better = |best: Color, ink: Color| {
        if ink.contrast_ratio(ground) > best.contrast_ratio(ground) {
            ink
        } else {
            best
        }
    };
    better(better(inks[0], inks[1]), inks[2])
}

/// One look, at the size the window and the device ask for.
#[derive(Clone, Debug)]
pub struct Look {
    /// Which it is.
    pub shell: UiShellId,
    /// Its colors.
    pub palette: ShellPalette,
    /// Whether it is the dark one.
    pub dark: bool,
    /// Whether it is used by touch.
    pub touch: bool,
    /// How much larger than drawn everything is, for a larger text.
    pub scale: f32,
    /// The two ends of its gradient.
    pub gradient: [Color; 2],
    /// The color of figures.
    pub figure: Color,
    /// The corner of a panel, a card, and a control.
    pub corners: [f32; 3],
    /// Whether corners are cut rather than round.
    pub cut: bool,
    /// Whether titles, tabs, and buttons are in capitals.
    pub capitals: bool,
    /// The face of names, and of titles.
    pub faces: [Face; 2],
    /// How what is picked is drawn.
    pub picked: Picked,
    /// How sliders are drawn.
    pub track: Track,
    /// How cards are drawn.
    pub cards: Cards,
    /// Whether a panel has a line of the gradient along its top.
    pub ribbon: bool,
    /// Whether every tab has its mark above its name, where there is room for the name alone too.
    pub marked_tabs: bool,
}

impl Look {
    /// The look of `state` on a window of `metrics`.
    pub fn new(state: &UiState, metrics: &DisplayMetrics) -> Self {
        let (shell, dark) = (state.active_shell, state.theme_dark);
        let mode = if dark {
            ThemeMode::Dark
        } else {
            ThemeMode::Light
        };
        let grade = if state.more_contrast || state.less_glass {
            Translucency::Opaque
        } else {
            grade_of(state.translucency)
        };
        let mut palette = ShellPalette::for_shell(shell, mode, grade);
        if state.more_contrast {
            // No text is softer than another, and every control has an edge that is seen.
            palette.text_secondary = palette.text_primary;
            palette.text_muted = palette.text_primary;
            palette.border_subtle = palette.text_primary.with_alpha(170);
            palette.border_strong = palette.text_primary;
        }
        let pair = |dark_ones: [u32; 2], light_ones: [u32; 2]| {
            (if dark { dark_ones } else { light_ones }).map(Color::hex)
        };
        let base = Self {
            shell,
            palette,
            dark,
            touch: metrics.touch,
            scale: state.text_scale.clamp(0.8, 2.0),
            gradient: [palette.accent; 2],
            figure: palette.accent,
            corners: [18.0, 14.0, 10.0],
            cut: false,
            capitals: false,
            faces: [Face::Regular, Face::Bold],
            picked: Picked::Tinted,
            track: Track::Line,
            cards: Cards::Framed,
            ribbon: false,
            marked_tabs: false,
        };
        match shell {
            UiShellId::Tactile => Self {
                gradient: pair([0xe93a78, 0xc2255c], [0xb21b4f, 0xa01445]),
                figure: palette.warning,
                corners: [20.0, 14.0, 12.0],
                faces: [Face::Bold, Face::Bold],
                picked: Picked::Filled,
                track: Track::Bar,
                marked_tabs: true,
                ..base
            },
            UiShellId::Aura => Self {
                gradient: pair([0xf3a4cf, 0x89dfe8], [0xf09ccb, 0x86d9e6]),
                figure: palette.accent,
                corners: [20.0, 14.0, 12.0],
                ..base
            },
            UiShellId::Vector01 => Self {
                gradient: pair([0x00e5ff, 0x16b981], [0x036682, 0x0a6d42]),
                corners: [8.0, 5.0, 4.0],
                cut: true,
                capitals: true,
                faces: [Face::MonoBold, Face::MonoBold],
                cards: Cards::Headed,
                ..base
            },
            UiShellId::Pulse => Self {
                gradient: pair([0xec4899, 0x8b5cf6], [0xb81667, 0x6d28d9]),
                figure: palette.focus_halo,
                corners: [14.0, 12.0, 9.0],
                faces: [Face::Regular, Face::Bold],
                ribbon: true,
                ..base
            },
            UiShellId::Classic => Self {
                gradient: pair([0xec4899, 0xf472b6], [0xa82a69, 0x8f2359]),
                figure: palette.accent,
                corners: [0.0, 12.0, 8.0],
                faces: [Face::Regular, Face::Bold],
                picked: Picked::Tinted,
                track: Track::Line,
                cards: Cards::Framed,
                ..base
            },
        }
    }

    /// Whether the open interface has the whole window, so that a press beside it closes it; where
    /// it has not, the stream between its parts stays the session's.
    pub fn takes_window(&self, metrics: &DisplayMetrics) -> bool {
        if self.shell == UiShellId::Classic {
            return false;
        }
        matches!(self.shell, UiShellId::Tactile | UiShellId::Aura)
            || metrics.safe_rect()[2] < self.px(1_000.0)
    }

    /// A length of the design at this look's size.
    pub fn px(&self, length: f32) -> f32 {
        length * self.scale
    }

    /// The height of a control: one a finger can hit where it is used by touch.
    pub fn control(&self) -> f32 {
        self.px(if self.touch { 48.0 } else { 36.0 })
    }

    /// The gap between two controls.
    pub fn gap(&self) -> f32 {
        self.px(8.0)
    }

    /// The room between a card's edge and what is in it.
    pub fn pad(&self) -> f32 {
        self.px(if self.cards == Cards::Framed {
            12.0
        } else {
            0.0
        })
    }

    /// The size of ordinary text.
    pub fn body(&self) -> f32 {
        self.px(if self.touch { 14.0 } else { 13.0 })
    }

    /// The size of small text.
    pub fn small(&self) -> f32 {
        self.px(if self.touch { 12.0 } else { 11.0 })
    }

    /// Words as this look writes titles, tabs, and buttons.
    pub fn case(&self, words: &str) -> String {
        if self.capitals {
            words.to_uppercase()
        } else {
            words.to_owned()
        }
    }

    /// The ink that reads best on `ground` of the palette's, white, and black.
    pub fn ink_on(&self, ground: Color) -> Color {
        best_ink(
            ground,
            [self.palette.text_primary, Color::WHITE, Color::BLACK],
        )
    }

    /// `ink` for words that stand on a panel itself, where they read there whatever the desktop
    /// behind it shows, else what does.
    pub fn on_panel(&self, ink: Color) -> Color {
        let panel = self.palette.surface_1;
        let ground = panel.blend_over(self.palette.bg_canvas);
        let lost = |behind| ink.contrast_ratio(panel.blend_over(behind)) < 3.0;
        if lost(Color::BLACK) || lost(Color::WHITE) {
            self.ink_on(ground)
        } else {
            self.legible(ink, ground)
        }
    }

    /// `ink` where it reads on `ground`, else what does.
    pub fn legible(&self, ink: Color, ground: Color) -> Color {
        if ink.contrast_ratio(ground) >= 4.5 {
            ink
        } else {
            self.ink_on(ground)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::ViewportPreset;

    #[test]
    fn words_on_a_panel_keep_their_color_only_where_it_reads_over_any_desktop() {
        for shell in UiShellId::ALL {
            for dark in [true, false] {
                for level in 0..4 {
                    let state = UiState {
                        active_shell: shell,
                        theme_dark: dark,
                        translucency: clear_percent(level),
                        ..UiState::default()
                    };
                    let look = Look::new(&state, &ViewportPreset::Desktop1080p.metrics());
                    let p = look.palette;
                    for ink in [p.accent, look.figure, p.warning, p.danger] {
                        let ink = look.on_panel(ink);
                        for behind in [Color::BLACK, Color::WHITE] {
                            let reads = ink.contrast_ratio(p.surface_1.blend_over(behind));
                            assert!(
                                reads >= 3.0,
                                "{shell:?} dark={dark} {level}: {ink:?} {reads:.2}"
                            );
                        }
                    }
                }
            }
        }
    }
}
