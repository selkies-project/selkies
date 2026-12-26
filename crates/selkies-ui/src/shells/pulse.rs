/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! PULSE shell: Kinetic Obsidian Console & Dual-Wing Native OSD for Selkies.
//!
//! Renders a GPU-animated, high-contrast console overlay built for unified 4-way gamepad,
//! keyboard, mouse, and touch operation over a live remote stream:
//! - **Idle (`!state.dashboard_open && open_t <= 0.01`)**: a sleek, low-glare draggable kinetic
//!   ring activator (`activator`, `26x26` px desktop resting obsidian medallion with thin muted
//!   magenta-violet ring and zero resting halo, or pulsing crimson dot while recording; `>= 48x48`
//!   px with `>= 8px` safe-area margin on touch) that anchors flush to its snapped edge
//!   (`Top`/`Bottom`/`Left`/`Right`) and expands cleanly inward via GPU spring
//!   (`state.motion.activator_hover`) into a `132x32` px obsidian pill showing `Selkies · <fps>`.
//!   Universal floating telemetry is rendered centrally by [`crate::widgets::draw_stats_overlay`].
//! - **Desktop / Tablet Open (`!metrics.is_mobile() && safe_w >= 900`)**: a Dual-Wing Native OSD
//!   whose Top Status Bar, content-fitted Left Quick Session Rail, content-fitted Right
//!   Configuration & Tools Blade, and (on non-touch desktop/gamepad) Bottom PromptFont Legend
//!   (`Guide / LB+RB+Start` and `B Close`) slide smoothly in from the four viewport edges via
//!   `state.motion.open_spring`, leaving a completely unobstructed, pass-through interactive
//!   center aperture over the live stream.
//! - **Mobile Portrait & Landscape (`metrics.is_mobile()` or narrow `< 900`)**: a unified
//!   scrollable kinetic obsidian sheet inside `metrics.safe_rect()` with a pinned top header
//!   (`Selkies`, `Disp 1`, `Find`, `Close`, `>= 48px` on touch), a pinned 5-tab bar (`Video`,
//!   `Display`, `Audio`, `Tools`, `Stats`), zero bottom gamepad legend waste on touch, and a
//!   clipped kinetic-scroll + rubber-band body (`state.shell_scroll`) using 1 column in portrait
//!   and a roomy 2-column grid in phone landscape so every encoder chip, slider, toggle, and
//!   quick-rail tool remains reachable with zero dropped controls.

use crate::contract::{DisplayMode, InputOwnership, SessionRole, TransportKind, UiShellId};
use crate::draw::{Canvas, TextAlign};
use crate::font::Face;
use crate::icons;
use crate::input::DisplayMetrics;
use crate::inspect::{ElementRole, RegionKind};
use crate::settings::ConditionalContext;
use crate::state::{
    ActivatorEdge, GRAB_SHORTCUT_PRESETS, MediaPlayerInfo, RenderableFlags, StatsOverlayMode,
    TelemetryTile, UiState,
};
use crate::theme::{Color, ShellPalette, ThemeMode, Translucency};
use crate::ui_kit;
use crate::widgets;

/// Minimum interactive hit-target extent on touch viewports.
const TOUCH_MIN_PX: f32 = 48.0;

/// Standard gutter between sibling interactive controls to guarantee zero hit overlap.
const GAP: f32 = 6.0;

/// Safe-area width threshold for the full Dual-Wing OSD with a transparent center aperture.
const DUAL_WING_APERTURE_MIN_W: f32 = 900.0;

/// Five canonical bumper tab titles (`tab:0..=4`).
const TAB_TITLES: [&str; 5] = ["Video", "Display", "Audio", "Tools", "Telemetry"];

/// Mobile 5-tab bar titles (`tab:0..=4`) sized to stay crisp and untruncated on phones.
const TAB_MOBILE: [&str; 5] = ["Video", "Display", "Audio", "Tools", "Stats"];

/// Abbreviated bumper tab titles for ultra-narrow viewports.
const TAB_SHORT: [&str; 5] = ["Vid", "Dsp", "Aud", "Tls", "Stat"];

/// Direct translucency tiers wired to `set:translucency:0..=3`.
const TRANSLUCENCY_TIERS: [(&str, &str, u8); 4] = [
    ("set:translucency:0", "Opaque", 0),
    ("set:translucency:1", "Subtle", 1),
    ("set:translucency:2", "Glass", 2),
    ("set:translucency:3", "Airy", 3),
];

/// Derived kinetic-obsidian (dark) or crisp-frost (light) visual tokens for PULSE.
#[derive(Clone, Copy, Debug)]
struct PulseTheme {
    palette: ShellPalette,
    dark: bool,
    violet: Color,
    pink_hi: Color,
    violet_hi: Color,
    panel_top: Color,
    panel_bot: Color,
    card_fill: Color,
    card_border: Color,
    btn_fill: Color,
    recess_fill: Color,
    shadow: Color,
    specular_alpha: u8,
}

impl PulseTheme {
    /// Builds the PULSE visual token set for `state`.
    fn from_state(state: &UiState) -> Self {
        let dark = state.theme_dark;
        let mode = if dark {
            ThemeMode::Dark
        } else {
            ThemeMode::Light
        };
        let palette = ShellPalette::for_shell(
            UiShellId::Pulse,
            mode,
            translucency_tier(state.translucency),
        );
        let ga = palette.glass_alpha;
        let card_a = ga.saturating_add(8);
        let btn_a = ga.saturating_add(16);

        if dark {
            Self {
                palette,
                dark: true,
                violet: Color::hex(0x8b5cf6),
                pink_hi: Color::hex(0xf472b6),
                violet_hi: Color::hex(0xc4b5fd),
                panel_top: Color::hex(0x111524).with_alpha(ga),
                panel_bot: Color::hex(0x0b0e18).with_alpha(ga),
                card_fill: Color::hex(0x141929).with_alpha(card_a),
                card_border: Color::rgba(148, 163, 184, 42),
                btn_fill: Color::hex(0x1a2136).with_alpha(btn_a),
                recess_fill: Color::hex(0x090c14).with_alpha(card_a),
                shadow: Color::rgba(0, 0, 0, 155),
                specular_alpha: 28,
            }
        } else {
            Self {
                palette,
                dark: false,
                violet: Color::hex(0x7c3aed),
                pink_hi: Color::hex(0xba1668),
                violet_hi: Color::hex(0x6d28d9),
                panel_top: Color::hex(0xf9fbff).with_alpha(ga),
                panel_bot: Color::hex(0xedf1fa).with_alpha(ga),
                card_fill: Color::hex(0xeff3fb).with_alpha(card_a),
                card_border: Color::rgba(24, 30, 52, 42),
                btn_fill: Color::hex(0xe4eaf7).with_alpha(btn_a),
                recess_fill: Color::hex(0xdde4f4).with_alpha(card_a),
                shadow: Color::rgba(15, 23, 42, 48),
                specular_alpha: 150,
            }
        }
    }

    /// Returns the opaque panel backing color for WCAG contrast checks.
    fn panel_opaque(&self) -> Color {
        self.panel_top
            .lerp(self.panel_bot, 0.5)
            .blend_over(self.palette.bg_canvas)
    }

    /// Returns the opaque inner card backing color for WCAG contrast checks.
    fn card_opaque(&self) -> Color {
        self.card_fill.blend_over(self.panel_opaque())
    }

    /// Returns the magenta brand accent color.
    const fn magenta(&self) -> Color {
        self.palette.accent
    }

    /// Returns the cyan focus halo accent color.
    const fn cyan(&self) -> Color {
        self.palette.focus_halo
    }

    /// Returns the emerald live pipeline accent color.
    const fn emerald(&self) -> Color {
        self.palette.success
    }
}

/// Shared per-frame rendering context threaded through PULSE helpers.
struct PulseCtx<'a> {
    state: &'a UiState,
    metrics: &'a DisplayMetrics,
    theme: PulseTheme,
    flags: RenderableFlags,
    cond: ConditionalContext,
    focused_id: Option<&'a str>,
    is_gpu: bool,
}

impl<'a> PulseCtx<'a> {
    /// Returns the normalized hover glow (`0.0..=1.0`) for semantic element `id`.
    fn hover_t(&self, id: &str) -> f32 {
        if self.is_gpu {
            self.state.motion.hover_value(id)
        } else if self.state.hovered_id.as_deref() == Some(id) {
            1.0
        } else {
            0.0
        }
    }

    /// Returns the smooth toggle thumb position (`0.0..=1.0`) for setting `key`.
    fn toggle_t(&self, key: &str, target_on: bool) -> f32 {
        if self.is_gpu {
            self.state.motion.toggle_value(key, target_on)
        } else if target_on {
            1.0
        } else {
            0.0
        }
    }

    /// Returns the standard interactive control height (`48` px on touch, `30` px on desktop).
    fn btn_h(&self) -> f32 {
        if self.metrics.touch {
            TOUCH_MIN_PX
        } else {
            30.0
        }
    }
}

/// Visual state and metadata for a single interactive PULSE pill button.
#[derive(Clone, Copy, Debug)]
struct PillStyle {
    role: ElementRole,
    focused: bool,
    active: bool,
    danger: bool,
    emerald: bool,
    icon: Option<&'static str>,
    font_size: f32,
}

/// Descriptor for one interactive button inside a horizontal or grid strip.
struct ActionItem {
    id: String,
    label: String,
    role: ElementRole,
    active: bool,
    danger: bool,
    emerald: bool,
    icon: Option<&'static str>,
}

/// Renders one complete PULSE frame onto `canvas` for `state`, `metrics`, and `focused_id`.
pub fn draw(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    focused_id: Option<&str>,
) {
    let safe = metrics.safe_rect();
    if safe[2] < 40.0 || safe[3] < 40.0 {
        return;
    }

    let is_gpu = canvas.is_gpu();
    let open_t = if is_gpu {
        let sp = state.motion.open_spring;
        if state.dashboard_open && sp.target <= 0.01 && sp.current <= 0.01 {
            1.0
        } else {
            safe_clamp(sp.current, 0.0, 1.0)
        }
    } else if state.dashboard_open {
        1.0
    } else {
        0.0
    };

    let ctx = PulseCtx {
        state,
        metrics,
        theme: PulseTheme::from_state(state),
        flags: state.renderable(),
        cond: conditional_context(state),
        focused_id,
        is_gpu,
    };

    if !state.dashboard_open && open_t <= 0.01 {
        if ctx.flags.chrome {
            draw_idle_activator(canvas, &ctx, safe);
        }
        return;
    }

    if safe[2] < 260.0 || safe[3] < 200.0 {
        draw_ultra_compact_osd(canvas, &ctx, safe);
    } else if !metrics.is_mobile() && safe[2] >= DUAL_WING_APERTURE_MIN_W && metrics.width >= 900 {
        draw_dual_wing_osd(canvas, &ctx, safe, open_t);
    } else {
        draw_mobile_sheet_osd(canvas, &ctx, safe, open_t);
    }
}

/// Safely clamps `value` into `[lo, hi]`, guarding against non-finite inputs and inverted bounds.
fn safe_clamp(value: f32, lo: f32, hi: f32) -> f32 {
    let upper = hi.max(lo);
    if value.is_finite() {
        value.clamp(lo, upper)
    } else {
        lo
    }
}

/// Maps percentage translucency (`0..=100`) to a [`Translucency`] tier.
fn translucency_tier(pct: u8) -> Translucency {
    if pct >= 96 {
        Translucency::Opaque
    } else if pct >= 86 {
        Translucency::Subtle
    } else if pct >= 70 {
        Translucency::Balanced
    } else {
        Translucency::Airy
    }
}

/// Maps percentage translucency (`0..=100`) to the active direct tier index (`0..=3`).
fn active_translucency_index(pct: u8) -> u8 {
    if pct >= 94 {
        0
    } else if pct >= 82 {
        1
    } else if pct >= 70 {
        2
    } else {
        3
    }
}

/// Renders the sleek, low-glare draggable kinetic ring activator when the dashboard is minimized.
///
/// Resting desktop size is a `26x26` px obsidian circular medallion with a thin muted
/// magenta-violet ring and zero resting halo (or pulsing crimson dot while recording). Anchors
/// flush to its snapped viewport edge (`Top`/`Bottom`/`Left`/`Right`) from
/// [`crate::state::ActivatorState::effective_position`] and expands cleanly inward via
/// `state.motion.activator_hover` into a `132x32` px obsidian pill (`Selkies · 60`) with gentle
/// hover glow and zero clipping. Touch viewports keep the target `>= 48x48` px cleanly inside
/// `safe` with `>= 8px` margin from every edge.
fn draw_idle_activator(canvas: &mut Canvas, ctx: &PulseCtx<'_>, safe: [f32; 4]) {
    let state = ctx.state;
    let theme = &ctx.theme;
    let margin = if ctx.metrics.touch { 8.0_f32 } else { 2.0_f32 };

    let hover_t = if ctx.metrics.touch || state.activator.dragging {
        0.0
    } else if ctx.is_gpu {
        safe_clamp(state.motion.activator_hover.current, 0.0, 1.0)
    } else if state.hovered_id.as_deref() == Some("activator") {
        1.0
    } else {
        0.0
    };

    let (rest_w, rest_h, bloom_w, bloom_h) = if ctx.metrics.touch {
        (
            TOUCH_MIN_PX.min(safe[2]),
            TOUCH_MIN_PX.min(safe[3]),
            146.0_f32,
            TOUCH_MIN_PX.min(safe[3]),
        )
    } else {
        (
            26.0_f32.min(safe[2]),
            26.0_f32.min(safe[3]),
            132.0_f32,
            32.0_f32,
        )
    };
    let max_w = (safe[2] - margin * 2.0).max(rest_w).min(safe[2]);
    let max_h = (safe[3] - margin * 2.0).max(rest_h).min(safe[3]);
    let w = (rest_w + (bloom_w - rest_w) * hover_t).min(max_w);
    let h = (rest_h + (bloom_h - rest_h) * hover_t).min(max_h);

    let (x_frac, y_frac, edge) = state.activator.effective_position(UiShellId::Pulse);
    let cx = safe[0] + safe_clamp(x_frac, 0.0, 1.0) * safe[2];
    let cy = safe[1] + safe_clamp(y_frac, 0.0, 1.0) * safe[3];
    let pad_x = margin.min(((safe[2] - w) * 0.5).max(0.0));
    let pad_y = margin.min(((safe[3] - h) * 0.5).max(0.0));
    let min_x = safe[0] + pad_x;
    let max_x = (safe[0] + safe[2] - w - pad_x).max(min_x);
    let min_y = safe[1] + pad_y;
    let max_y = (safe[1] + safe[3] - h - pad_y).max(min_y);

    // Anchor flush to the snapped edge margin and expand inward on hover without clipping.
    let (x, y) = match edge {
        ActivatorEdge::Top => (safe_clamp(cx - w * 0.5, min_x, max_x), min_y),
        ActivatorEdge::Bottom => (safe_clamp(cx - w * 0.5, min_x, max_x), max_y),
        ActivatorEdge::Left => (min_x, safe_clamp(cy - h * 0.5, min_y, max_y)),
        ActivatorEdge::Right => (max_x, safe_clamp(cy - h * 0.5, min_y, max_y)),
        ActivatorEdge::Free => (
            safe_clamp(cx - w * 0.5, min_x, max_x),
            safe_clamp(cy - h * 0.5, min_y, max_y),
        ),
    };
    let rect = [x, y, w, h];

    let focused = ctx.focused_id == Some("activator");
    let vis = if state.activator.auto_hide && !state.activator.dragging {
        state.activator.visibility.clamp(0.0, 1.0)
    } else {
        1.0
    };
    let bg_opaque = theme.panel_opaque();
    let title = state.app_title();
    let label_ink_raw = safe_ink(
        if state.recording.active {
            theme.palette.danger
        } else {
            theme.palette.text_primary
        },
        bg_opaque,
        &theme.palette,
    );

    canvas.begin_region(RegionKind::Osd, "Selkies Activator", rect);

    if vis > 0.01 {
        let scale_a = |a: u8| safe_clamp((f32::from(a) * vis).round(), 0.0, 255.0) as u8;
        let paint_rect = if ctx.metrics.touch && hover_t < 0.35 {
            let sz = 30.0_f32.min(rect[2]).min(rect[3]);
            let px = match edge {
                ActivatorEdge::Left => rect[0],
                ActivatorEdge::Right => rect[0] + rect[2] - sz,
                _ => rect[0] + (rect[2] - sz) * 0.5,
            };
            let py = match edge {
                ActivatorEdge::Top => rect[1],
                ActivatorEdge::Bottom => rect[1] + rect[3] - sz,
                _ => rect[1] + (rect[3] - sz) * 0.5,
            };
            [px, py, sz, sz]
        } else {
            rect
        };
        let [px, py, pw, ph] = paint_rect;
        let radius = ph * 0.5;

        let rec_pulse = if state.recording.active {
            0.55 + 0.45 * (state.motion.pulse_secs * 5.0).sin().abs()
        } else {
            0.0
        };

        // Zero resting halo: gentle glow appears ONLY on hover, focus, or active recording.
        if ctx.is_gpu {
            if state.recording.active {
                let halo_r = 16.0 + 18.0 * hover_t;
                let halo_a =
                    scale_a(safe_clamp((34.0 + 36.0 * rec_pulse).round(), 0.0, 255.0) as u8);
                canvas.radial_glow(
                    [px + pw * 0.5, py + ph * 0.5],
                    halo_r,
                    theme.palette.danger.with_alpha(halo_a),
                );
            } else if hover_t > 0.05 {
                let halo_r = 16.0 + 22.0 * hover_t;
                let halo_a = scale_a(safe_clamp((38.0 * hover_t).round(), 0.0, 255.0) as u8);
                let anchor_x = if edge == ActivatorEdge::Right {
                    px + pw - ph * 0.5
                } else {
                    px + ph * 0.5
                };
                let opposite_x = if edge == ActivatorEdge::Right {
                    px + ph * 0.5
                } else {
                    px + pw - ph * 0.5
                };
                canvas.radial_glow(
                    [anchor_x, py + ph * 0.5],
                    halo_r,
                    theme.magenta().with_alpha(halo_a),
                );
                if hover_t > 0.2 {
                    canvas.radial_glow(
                        [opposite_x, py + ph * 0.5],
                        halo_r * 0.85,
                        theme.cyan().with_alpha(scale_a(safe_clamp(
                            (32.0 * hover_t).round(),
                            0.0,
                            255.0,
                        ) as u8)),
                    );
                }
            }
            if focused {
                canvas.focus_glow(
                    paint_rect,
                    radius,
                    8.0,
                    theme.cyan().with_alpha(scale_a(128)),
                );
            }
        }

        let muted_ring = ui_kit::lerp_color(theme.magenta(), theme.violet, 0.55)
            .with_alpha(if theme.dark { 96 } else { 112 });
        let hover_ring = ui_kit::lerp_color(theme.magenta(), theme.cyan(), 0.45).with_alpha(200);
        let ring_raw = if focused {
            theme.cyan()
        } else if state.recording.active {
            theme.palette.danger.with_alpha(205)
        } else if hover_t > 0.02 {
            ui_kit::lerp_color(muted_ring, hover_ring, hover_t)
        } else {
            muted_ring
        };
        let ring_col = ring_raw.with_alpha(scale_a(ring_raw.a));

        let spec_a = scale_a(if theme.dark {
            safe_clamp((10.0 + 18.0 * hover_t).round(), 0.0, 255.0) as u8
        } else {
            safe_clamp((54.0 + 68.0 * hover_t).round(), 0.0, 255.0) as u8
        });
        let rest_shadow = Color::rgba(0, 0, 0, scale_a(if theme.dark { 96 } else { 34 }));

        ui_kit::glass_panel(
            canvas,
            paint_rect,
            radius,
            theme.panel_top.with_alpha(scale_a(theme.panel_top.a)),
            theme.panel_bot.with_alpha(scale_a(theme.panel_bot.a)),
            Color::TRANSPARENT,
            spec_a,
            if ctx.is_gpu {
                rest_shadow
            } else {
                Color::TRANSPARENT
            },
        );
        canvas.outline(
            paint_rect,
            radius,
            if focused {
                1.75
            } else if hover_t > 0.25 {
                1.35
            } else {
                1.0
            },
            ring_col,
        );

        let expanded = hover_t >= 0.35 && pw >= 88.0;
        let right_anchored = expanded && edge == ActivatorEdge::Right;
        let mark_max = (ph - 6.0).max(10.0);
        let mark_sz = if expanded {
            safe_clamp(ph - 10.0, 14.0_f32.min(mark_max), 22.0_f32.min(mark_max))
        } else {
            safe_clamp(ph - 8.0, 12.0_f32.min(mark_max), 20.0_f32.min(mark_max))
        };
        let mark_x = if right_anchored {
            px + pw - mark_sz - 6.0
        } else if expanded {
            px + 6.0
        } else {
            px + (pw - mark_sz) * 0.5
        };
        let mark_y = py + (ph - mark_sz) * 0.5;
        let mark_rect = [mark_x, mark_y, mark_sz, mark_sz];

        if state.recording.active {
            let dot_r = safe_clamp(mark_sz * 0.34, 3.5, 7.5);
            let dcx = mark_x + mark_sz * 0.5;
            let dcy = mark_y + mark_sz * 0.5;
            if ctx.is_gpu {
                let glow_a =
                    scale_a(safe_clamp((72.0 + 96.0 * rec_pulse).round(), 0.0, 255.0) as u8);
                canvas.radial_glow(
                    [dcx, dcy],
                    dot_r * 2.0,
                    theme.palette.danger.with_alpha(glow_a),
                );
            }
            canvas.circle(
                [dcx, dcy],
                dot_r,
                theme.palette.danger.with_alpha(scale_a(255)),
            );
        } else if expanded {
            ui_kit::draw_selkies_mark(
                canvas,
                mark_rect,
                theme.magenta().with_alpha(scale_a(255)),
                theme.violet.with_alpha(scale_a(255)),
                Color::WHITE.with_alpha(scale_a(255)),
            );
        } else {
            let glyph_ink = safe_ink(
                ui_kit::lerp_color(theme.palette.text_secondary, theme.pink_hi, 0.38),
                bg_opaque,
                &theme.palette,
            );
            let icon_sz = safe_clamp(mark_sz * 0.72, 10.0, 16.0);
            canvas.icon(
                mark_rect,
                icon_sz,
                icons::ui::MONITOR,
                glyph_ink.with_alpha(scale_a(glyph_ink.a)),
            );
        }

        let pill_text = if state.recording.active {
            format!("{title} · REC")
        } else {
            format!("{title} · {:.0}", live_fps(state))
        };

        if expanded {
            let (text_x, text_w, align) = if right_anchored {
                let tx = px + 8.0;
                let tw = (mark_x - tx - 6.0).max(0.0);
                (tx, tw, TextAlign::Right)
            } else {
                let tx = mark_x + mark_sz + 7.0;
                let tw = (px + pw - tx - 8.0).max(0.0);
                (tx, tw, TextAlign::Left)
            };
            draw_fitted_face(
                canvas,
                [text_x, py + 2.0, text_w, (ph - 4.0).max(0.0)],
                if ctx.metrics.touch { 12.0 } else { 11.5 },
                Face::Bold,
                label_ink_raw.with_alpha(scale_a(label_ink_raw.a)),
                align,
                &pill_text,
            );
        }
    }

    canvas.tag_element(
        "activator",
        ElementRole::Button,
        if state.recording.active {
            "Selkies Recording"
        } else {
            title
        },
        rect,
        focused,
        true,
        Some(label_ink_raw),
        Some(bg_opaque),
    );
    canvas.end_region();
}

/// Renders an ultra-compact single-surface mini-OSD for extreme narrow or short viewports
/// (`safe_w < 260` or `safe_h < 200`) with zero clipping, zero overlap, and zero panics.
fn draw_ultra_compact_osd(canvas: &mut Canvas, ctx: &PulseCtx<'_>, safe: [f32; 4]) {
    let theme = &ctx.theme;
    let pad = 4.0_f32.min((safe[2] * 0.1).min(safe[3] * 0.1));
    let card_rect = [
        safe[0] + pad,
        safe[1] + pad,
        (safe[2] - pad * 2.0).max(0.0),
        (safe[3] - pad * 2.0).max(0.0),
    ];
    if card_rect[2] < 24.0 || card_rect[3] < 24.0 {
        return;
    }

    canvas.begin_region(RegionKind::Chrome, "Selkies Compact OSD", card_rect);
    let bg_opaque = theme.panel_opaque();
    ui_kit::glass_panel(
        canvas,
        card_rect,
        8.0,
        theme.panel_top,
        theme.panel_bot,
        theme.card_border,
        theme.specular_alpha,
        if ctx.is_gpu {
            theme.shadow
        } else {
            Color::TRANSPARENT
        },
    );

    let inner_pad = 4.0_f32;
    let ix = card_rect[0] + inner_pad;
    let iy = card_rect[1] + inner_pad;
    let iw = (card_rect[2] - inner_pad * 2.0).max(0.0);
    let ih = (card_rect[3] - inner_pad * 2.0).max(0.0);

    let btn_h = if ctx.metrics.touch {
        TOUCH_MIN_PX.min(ih)
    } else {
        28.0_f32.min(ih)
    };
    if ih >= btn_h * 2.0 + 22.0 && iw >= 120.0 {
        let hdr_h = 16.0;
        draw_fitted_face(
            canvas,
            [ix, iy, iw, hdr_h],
            11.0,
            Face::Bold,
            safe_ink(theme.pink_hi, bg_opaque, &theme.palette),
            TextAlign::Left,
            ctx.state.app_title(),
        );
        let row1_y = iy + hdr_h + 4.0;
        let top_items = [
            ActionItem {
                id: "modal:palette".to_owned(),
                label: "Find".to_owned(),
                role: ElementRole::Button,
                active: false,
                danger: false,
                emerald: false,
                icon: None,
            },
            ActionItem {
                id: "close_dashboard".to_owned(),
                label: "Close".to_owned(),
                role: ElementRole::Button,
                active: true,
                danger: false,
                emerald: false,
                icon: None,
            },
        ];
        draw_action_row(
            canvas,
            ctx,
            bg_opaque,
            [ix, row1_y, iw, btn_h],
            &top_items,
            10.0,
        );

        let row2_y = row1_y + btn_h + 4.0;
        if row2_y + btn_h <= iy + ih + 0.5 {
            let stats_items = build_stats_overlay_items(ctx.state);
            draw_action_row(
                canvas,
                ctx,
                bg_opaque,
                [ix, row2_y, iw, btn_h],
                &stats_items,
                9.5,
            );
        }
    } else {
        let by = iy + (ih - btn_h) * 0.5;
        let label = if iw >= 52.0 { "Close" } else { "X" };
        draw_pill_button(
            canvas,
            ctx,
            bg_opaque,
            [ix, by, iw, btn_h],
            "close_dashboard",
            label,
            PillStyle {
                role: ElementRole::Button,
                focused: ctx.focused_id == Some("close_dashboard"),
                active: true,
                danger: false,
                emerald: false,
                icon: None,
                font_size: 10.0,
            },
        );
    }

    canvas.end_region();
}

/// Renders the full Dual-Wing Console Native OSD (`safe_w >= 900`) with GPU slide-in transitions,
/// content-fitted wing heights (zero dead voids), and a 100% transparent, pass-through interactive
/// center aperture between the two wings.
fn draw_dual_wing_osd(canvas: &mut Canvas, ctx: &PulseCtx<'_>, safe: [f32; 4], open_t: f32) {
    let pad = 12.0;
    let inner_x = safe[0] + pad;
    let inner_y = safe[1] + pad;
    let inner_w = (safe[2] - pad * 2.0).max(0.0);
    let inner_h = (safe[3] - pad * 2.0).max(0.0);

    let topbar_h = if ctx.metrics.touch { 56.0 } else { 44.0 };
    let show_footer = !ctx.metrics.touch;
    let footer_h = if show_footer { 32.0 } else { 0.0 };
    let gap_v = 8.0;

    let wings_y = inner_y + topbar_h + gap_v;
    let max_wings_h = if show_footer {
        (inner_h - topbar_h - footer_h - gap_v * 2.0).max(0.0)
    } else {
        (inner_h - topbar_h - gap_v).max(0.0)
    };
    let footer_y = inner_y + inner_h - footer_h;

    let (left_w, right_w) = if inner_w >= 1600.0 {
        (360.0, 560.0)
    } else if inner_w >= 1180.0 {
        (338.0, 516.0)
    } else {
        let lw_max = 340.0_f32.min((inner_w * 0.42).floor());
        let lw_min = 312.0_f32.min(lw_max);
        let lw = safe_clamp((inner_w * 0.34).floor(), lw_min, lw_max);
        let rw_avail = (inner_w - lw - 16.0).max(0.0);
        let rw_max = 504.0_f32.min(rw_avail);
        let rw_min = 456.0_f32.min(rw_max);
        let rw = safe_clamp((inner_w * 0.50).floor(), rw_min, rw_max);
        (lw, rw)
    };

    let left_h = left_wing_content_height(ctx, max_wings_h);
    let show_right_hdr = max_wings_h >= 240.0;
    let right_h = right_wing_content_height(ctx, right_w, max_wings_h, false, show_right_hdr, true);

    let slide = if ctx.is_gpu {
        safe_clamp(1.0 - open_t, 0.0, 1.0)
    } else {
        0.0
    };
    let top_dy = -(topbar_h + pad + 8.0) * slide;
    let left_dx = -(left_w + pad + 12.0) * slide;
    let right_dx = (right_w + pad + 12.0) * slide;
    let foot_dy = (footer_h + pad + 8.0) * slide;

    // 1. Full-width floating top status bar (slides from top).
    draw_top_status_bar(canvas, ctx, [inner_x, inner_y + top_dy, inner_w, topbar_h]);

    // 2. Content-fitted Left Quick Session Rail and Right Config Blade (center aperture clear).
    if left_h >= 48.0 {
        let left_rect = [inner_x + left_dx, wings_y, left_w, left_h];
        draw_left_quick_wing(canvas, ctx, left_rect);
    }
    if right_h >= 48.0 {
        let right_rect = [
            inner_x + inner_w - right_w + right_dx,
            wings_y,
            right_w,
            right_h,
        ];
        draw_right_config_wing(canvas, ctx, right_rect, false, show_right_hdr, true);
    }

    // 3. Bottom adaptive PromptFont input legend bar (desktop / gamepad non-touch only).
    if show_footer {
        draw_prompt_footer(
            canvas,
            ctx,
            [inner_x, footer_y + foot_dy, inner_w, footer_h],
        );
    }
}

/// Renders the unified scrollable PULSE mobile sheet for all `metrics.is_mobile()` viewports
/// (portrait `360x740`/`390x844`/`412x915` and landscape `844x390`/`915x412`) and narrow windows
/// (`< 900` px).
///
/// Pins the top header (`Selkies`, `Disp 1`, `Find`, `Close`, `>= 48px` on touch) and the 5-tab
/// bar (`Video`, `Display`, `Audio`, `Tools`, `Stats`), hides the gamepad prompt legend on touch,
/// and scrolls the entire Quick Session Rail plus active tab configuration smoothly inside
/// `canvas.push_clip(body_viewport)` with kinetic fling, rubber-band bounce, and a PULSE
/// magenta/cyan scrollbar. Landscape phones use a roomy 2-column scrollable grid.
fn draw_mobile_sheet_osd(canvas: &mut Canvas, ctx: &PulseCtx<'_>, safe: [f32; 4], open_t: f32) {
    let theme = &ctx.theme;
    let pad = 6.0_f32;
    let inner_x = safe[0] + pad;
    let inner_y = safe[1] + pad;
    let inner_w = (safe[2] - pad * 2.0).max(0.0);
    let inner_h = (safe[3] - pad * 2.0).max(0.0);
    if inner_w < 80.0 || inner_h < 80.0 {
        return;
    }

    let show_footer = !ctx.metrics.touch && inner_h >= 280.0;
    let footer_h = if show_footer { 26.0 } else { 0.0 };
    let footer_gap = if show_footer { 6.0 } else { 0.0 };
    let sheet_h = (inner_h - footer_h - footer_gap).max(0.0);

    let slide = if ctx.is_gpu {
        safe_clamp(1.0 - open_t, 0.0, 1.0)
    } else {
        0.0
    };
    let sheet_dy = (sheet_h * 0.22 + 20.0) * slide;
    let sheet_rect = [inner_x, inner_y + sheet_dy, inner_w, sheet_h];

    let is_landscape =
        ctx.metrics.is_phone_landscape() || (!ctx.metrics.is_portrait() && inner_w >= 600.0);
    let btn_h = if ctx.metrics.touch {
        TOUCH_MIN_PX
    } else {
        32.0
    };
    let hdr_pad_y = if is_landscape { 4.0 } else { 6.0 };
    let tab_pad_y = if is_landscape { 4.0 } else { 5.0 };
    let hdr_h = btn_h + hdr_pad_y * 2.0;
    let tab_bar_h = btn_h + tab_pad_y * 2.0;
    let pinned_h = (hdr_h + tab_bar_h + 4.0).min(sheet_h);
    let pinned_rect = [sheet_rect[0], sheet_rect[1], sheet_rect[2], pinned_h];
    let body_y = sheet_rect[1] + pinned_h;
    let body_h = (sheet_rect[1] + sheet_rect[3] - body_y).max(0.0);
    let body_viewport = [sheet_rect[0], body_y, sheet_rect[2], body_h];
    let panel_bg = theme.panel_opaque();

    // 1. Pinned Top Header + Pinned 5-Tab Bar inside RegionKind::Chrome.
    canvas.begin_region(RegionKind::Chrome, "Selkies Top Status Bar", pinned_rect);

    if ctx.is_gpu {
        canvas.radial_glow(
            [sheet_rect[0] + 64.0, sheet_rect[1] + 28.0],
            120.0,
            theme.magenta().with_alpha(34),
        );
        canvas.radial_glow(
            [sheet_rect[0] + sheet_rect[2] - 72.0, sheet_rect[1] + 28.0],
            120.0,
            theme.violet.with_alpha(32),
        );
    }
    ui_kit::glass_panel(
        canvas,
        sheet_rect,
        14.0,
        theme.panel_top,
        theme.panel_bot,
        theme.card_border,
        theme.specular_alpha,
        if ctx.is_gpu {
            theme.shadow
        } else {
            Color::TRANSPARENT
        },
    );
    // Signature PULSE kinetic top accent bar.
    canvas.grad_h(
        [
            sheet_rect[0] + 10.0,
            sheet_rect[1] + 1.0,
            (sheet_rect[2] - 20.0).max(0.0),
            2.5,
        ],
        1.5,
        theme.magenta(),
        theme.cyan(),
    );

    let hdr_rect = [sheet_rect[0], sheet_rect[1] + 2.0, sheet_rect[2], hdr_h];
    draw_mobile_pinned_header(canvas, ctx, panel_bg, hdr_rect, btn_h, is_landscape);
    canvas.hairline_h(
        sheet_rect[0] + 1.0,
        sheet_rect[1] + hdr_h + 2.0,
        sheet_rect[2] - 2.0,
        theme.card_border,
    );

    let tab_y = sheet_rect[1] + hdr_h + 3.0 + tab_pad_y;
    if tab_y + btn_h <= pinned_rect[1] + pinned_rect[3] + 0.5 {
        let active_tab = ctx.state.active_tab % TAB_TITLES.len();
        draw_mobile_tab_bar(
            canvas,
            ctx,
            panel_bg,
            [
                sheet_rect[0] + 8.0,
                tab_y,
                (sheet_rect[2] - 16.0).max(0.0),
                btn_h,
            ],
            active_tab,
        );
    }
    canvas.hairline_h(
        sheet_rect[0] + 1.0,
        body_y - 1.0,
        sheet_rect[2] - 2.0,
        theme.card_border,
    );
    canvas.end_region();

    // 2. Clipped, kinetic-scrollable body inside RegionKind::Content.
    if body_h >= 24.0 {
        canvas.begin_region(RegionKind::Content, "Mobile Sheet Body", body_viewport);
        canvas.push_clip(body_viewport);

        let scroll_offset = ctx.state.shell_scroll.visual_offset();
        let pad_l = 8.0_f32;
        let pad_r = 12.0_f32;
        let pad_top = 8.0_f32;
        let pad_bot = 12.0_f32;
        let content_x = body_viewport[0] + pad_l;
        let content_w = (body_viewport[2] - pad_l - pad_r).max(0.0);
        let start_y = body_viewport[1] + pad_top - scroll_offset;
        let active_tab = ctx.state.active_tab % TAB_TITLES.len();

        let content_end_y = if is_landscape && content_w >= 540.0 {
            let col_gap = 10.0_f32;
            let lw_hi = 340.0_f32.min((content_w * 0.46).floor());
            let lw_lo = 264.0_f32.min(lw_hi);
            let left_w = safe_clamp((content_w * 0.42).floor(), lw_lo, lw_hi);
            let right_w = (content_w - left_w - col_gap).max(0.0);
            let left_end = draw_mobile_quick_rail_section(
                canvas, ctx, panel_bg, content_x, start_y, left_w, true,
            );
            let right_end = draw_mobile_active_tab_section(
                canvas,
                ctx,
                panel_bg,
                content_x + left_w + col_gap,
                start_y,
                right_w,
                active_tab,
                true,
            );
            left_end.max(right_end)
        } else {
            let rail_end = draw_mobile_quick_rail_section(
                canvas, ctx, panel_bg, content_x, start_y, content_w, false,
            );
            let tab_start = rail_end + 8.0;
            draw_mobile_active_tab_section(
                canvas, ctx, panel_bg, content_x, tab_start, content_w, active_tab, false,
            )
        };

        let content_height = (content_end_y - start_y).max(0.0) + pad_top + pad_bot;
        canvas.pop_clip();
        canvas.register_scroll_area("shell", body_viewport, content_height);

        // PULSE magenta-to-cyan kinetic scrollbar on the right gutter.
        let bounce_t = safe_clamp(
            ctx.state.shell_scroll.overscroll.offset.abs() / 36.0,
            0.0,
            1.0,
        );
        let thumb_col = ui_kit::lerp_color(theme.magenta(), theme.cyan(), 0.28 + 0.52 * bounce_t)
            .with_alpha(if theme.dark { 220 } else { 196 });
        let track_col = theme
            .card_border
            .with_alpha(if theme.dark { 58 } else { 44 });
        ui_kit::draw_scrollbar(
            canvas,
            body_viewport,
            ctx.state.shell_scroll.pos,
            ctx.state.shell_scroll.overscroll.offset,
            content_height,
            thumb_col,
            track_col,
        );

        canvas.end_region();
    }

    // 3. Desktop/gamepad prompt footer ONLY on non-touch narrow windows.
    if show_footer {
        let foot_dy = (footer_h + pad + 8.0) * slide;
        draw_prompt_footer(
            canvas,
            ctx,
            [
                inner_x,
                inner_y + inner_h - footer_h + foot_dy,
                inner_w,
                footer_h,
            ],
        );
    }
}

/// Renders the pinned top bar inside the mobile sheet (`Selkies`, `Disp 1`, optional live FPS
/// badge in landscape, `Find`, and `Close`, all `>= 48px` tall on touch).
fn draw_mobile_pinned_header(
    canvas: &mut Canvas,
    ctx: &PulseCtx<'_>,
    panel_bg: Color,
    rect: [f32; 4],
    btn_h: f32,
    is_landscape: bool,
) {
    let state = ctx.state;
    let theme = &ctx.theme;
    let pad_x = 8.0_f32;
    let eff_btn_h = btn_h.min((rect[3] - 4.0).max(16.0));
    let btn_y = rect[1] + (rect[3] - eff_btn_h) * 0.5;

    let close_w =
        (if is_landscape { 76.0_f32 } else { 64.0_f32 }).min((rect[2] - pad_x * 2.0).max(24.0));
    let search_w = if is_landscape { 72.0_f32 } else { 56.0_f32 };
    let hub_w = if is_landscape { 68.0_f32 } else { 54.0_f32 };

    let close_x = (rect[0] + rect[2] - pad_x - close_w).max(rect[0] + pad_x);
    let show_search = close_x - GAP - search_w >= rect[0] + pad_x + 48.0;
    let search_x = close_x - GAP - search_w;
    let hub_anchor = if show_search { search_x } else { close_x };
    let hub_x = hub_anchor - GAP - hub_w;
    let show_hub =
        state.snapshot.capabilities.supports_sealskin_hub && hub_x >= rect[0] + pad_x + 48.0;

    if show_hub {
        draw_pill_button(
            canvas,
            ctx,
            panel_bg,
            [hub_x, btn_y, hub_w, eff_btn_h],
            "session:return_hub",
            "Hub",
            PillStyle {
                role: ElementRole::Button,
                focused: ctx.focused_id == Some("session:return_hub"),
                active: false,
                danger: false,
                emerald: false,
                icon: if is_landscape {
                    Some(icons::ui::LAYERS)
                } else {
                    None
                },
                font_size: 11.0,
            },
        );
    }

    if show_search {
        draw_pill_button(
            canvas,
            ctx,
            panel_bg,
            [search_x, btn_y, search_w, eff_btn_h],
            "modal:palette",
            "Find",
            PillStyle {
                role: ElementRole::Button,
                focused: ctx.focused_id == Some("modal:palette"),
                active: false,
                danger: false,
                emerald: false,
                icon: if is_landscape {
                    Some(icons::ui::SEARCH)
                } else {
                    None
                },
                font_size: 11.0,
            },
        );
    }

    draw_pill_button(
        canvas,
        ctx,
        panel_bg,
        [close_x, btn_y, close_w, eff_btn_h],
        "close_dashboard",
        "Close",
        PillStyle {
            role: ElementRole::Button,
            focused: ctx.focused_id == Some("close_dashboard"),
            active: false,
            danger: false,
            emerald: false,
            icon: None,
            font_size: 11.0,
        },
    );

    let mut right_edge = if show_hub {
        hub_x - 8.0
    } else if show_search {
        search_x - 8.0
    } else {
        close_x - 8.0
    };

    // Landscape phone header includes a live transport/FPS pill on the right of the title area.
    if is_landscape && right_edge - (rect[0] + pad_x) >= 270.0 {
        let fps_txt = format!(
            "{} · {:.0} FPS",
            transport_label(state.snapshot.transport),
            live_fps(state)
        );
        let badge_w = safe_clamp(
            canvas.measure_text_face(Face::MonoBold, 10.5, &fps_txt).0 + 20.0,
            96.0,
            152.0,
        );
        let badge_h = 24.0;
        let badge_x = right_edge - badge_w;
        let badge_y = rect[1] + (rect[3] - badge_h) * 0.5;
        let badge_bg = theme.magenta().with_alpha(38).blend_over(panel_bg);
        ui_kit::badge_pill(
            canvas,
            [badge_x, badge_y, badge_w, badge_h],
            &fps_txt,
            safe_ink(theme.pink_hi, badge_bg, &theme.palette),
            theme.magenta().with_alpha(38),
            theme.magenta().with_alpha(120),
        );
        right_edge = badge_x - 8.0;
    }

    // Left Selkies brand emblem + `state.app_title()` + Display badge.
    let emblem_sz = 26.0;
    let emblem_x = rect[0] + pad_x;
    let emblem_y = rect[1] + (rect[3] - emblem_sz) * 0.5;
    if emblem_x + emblem_sz + 4.0 <= right_edge {
        ui_kit::draw_selkies_mark(
            canvas,
            [emblem_x, emblem_y, emblem_sz, emblem_sz],
            theme.magenta(),
            theme.violet,
            Color::WHITE,
        );
    }

    let title = state.app_title();
    let word_x = emblem_x + emblem_sz + 7.0;
    let avail = (right_edge - word_x).max(0.0);
    let disp_lbl = if ctx.flags.is_secondary_display {
        if is_landscape { "Display 2" } else { "Disp 2" }
    } else if is_landscape {
        "Display 1"
    } else {
        "Disp 1"
    };
    let disp_w = if is_landscape { 74.0 } else { 56.0 };
    let show_disp = avail >= disp_w + 56.0;
    let title_measured = canvas.measure_text_face(Face::Bold, 14.0, title).0.ceil() + 2.0;
    let max_word = (avail - if show_disp { disp_w + 6.0 } else { 0.0 }).max(0.0);
    let word_w = title_measured.min(max_word);
    let brand_ink = safe_ink(theme.pink_hi, panel_bg, &theme.palette);
    if word_w >= 20.0 {
        draw_fitted_face(
            canvas,
            [word_x, rect[1] + 4.0, word_w, (rect[3] - 8.0).max(0.0)],
            14.0,
            Face::Bold,
            brand_ink,
            TextAlign::Left,
            title,
        );
    }

    if show_disp {
        let disp_x = word_x + word_w + 6.0;
        let disp_h = 24.0;
        let disp_y = rect[1] + (rect[3] - disp_h) * 0.5;
        canvas.grad_h(
            [disp_x, disp_y, disp_w, disp_h],
            7.0,
            theme.magenta(),
            theme.violet,
        );
        let disp_bg = theme.magenta().lerp(theme.violet, 0.5);
        let disp_ink = safe_ink(Color::WHITE, disp_bg, &theme.palette);
        draw_fitted_face(
            canvas,
            [disp_x + 4.0, disp_y + 2.0, disp_w - 8.0, disp_h - 4.0],
            10.0,
            Face::Bold,
            disp_ink,
            TextAlign::Center,
            disp_lbl,
        );
    }
}

/// Renders the pinned 5-tab bar (`Video`, `Display`, `Audio`, `Tools`, `Stats`) with a smooth GPU
/// sliding active pill driven by `state.motion.tab_spring` and `>= 48px` touch targets.
fn draw_mobile_tab_bar(
    canvas: &mut Canvas,
    ctx: &PulseCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
    active_tab: usize,
) {
    let theme = &ctx.theme;
    let labels = if rect[2] >= 280.0 {
        TAB_MOBILE
    } else {
        TAB_SHORT
    };
    let tab_ids = ["tab:0", "tab:1", "tab:2", "tab:3", "tab:4"];
    let tab_gap = 5.0_f32;
    let tab_w = ((rect[2] - tab_gap * 4.0) / 5.0).floor().max(1.0);

    for (idx, &tab_id) in tab_ids.iter().enumerate() {
        let tx = rect[0] + (idx as f32) * (tab_w + tab_gap);
        let tw = if idx == 4 {
            (rect[0] + rect[2] - tx).max(tab_w)
        } else {
            tab_w
        };
        let hover = ctx.hover_t(tab_id);
        let fill = if hover > 0.05 {
            ui_kit::lerp_color(
                theme.palette.surface_2.with_alpha(120),
                theme.btn_fill,
                hover,
            )
        } else {
            theme.palette.surface_2.with_alpha(120)
        };
        canvas.rounded_rect([tx, rect[1], tw, rect[3]], 8.0, fill);
    }

    let tab_t = if ctx.is_gpu {
        let sp = ctx.state.motion.tab_spring;
        if sp.is_settled() && (sp.target - (active_tab as f32)).abs() > 0.5 {
            active_tab as f32
        } else {
            safe_clamp(sp.current, 0.0, 4.0)
        }
    } else {
        active_tab as f32
    };
    let slide_x = rect[0] + tab_t * (tab_w + tab_gap);
    let slide_w = if tab_t >= 3.95 {
        (rect[0] + rect[2] - slide_x).max(tab_w)
    } else {
        tab_w
    };
    let slide_rect = [slide_x, rect[1], slide_w, rect[3]];
    let pill_l = theme.magenta().with_alpha(if theme.dark { 78 } else { 54 });
    let pill_r = theme.violet.with_alpha(if theme.dark { 88 } else { 62 });
    if ctx.is_gpu {
        canvas.focus_glow(slide_rect, 8.0, 6.0, theme.magenta().with_alpha(96));
    }
    canvas.grad_h(slide_rect, 8.0, pill_l, pill_r);
    canvas.outline(slide_rect, 8.0, 1.25, theme.magenta());

    let font_size = if rect[2] >= 460.0 { 11.5 } else { 10.5 };
    for idx in 0..5 {
        let tx = rect[0] + (idx as f32) * (tab_w + tab_gap);
        let tw = if idx == 4 {
            (rect[0] + rect[2] - tx).max(tab_w)
        } else {
            tab_w
        };
        let trect = [tx, rect[1], tw, rect[3]];
        let focused = ctx.focused_id == Some(tab_ids[idx]);
        let active = active_tab == idx;

        if ctx.is_gpu && focused {
            canvas.focus_glow(trect, 8.0, 8.0, theme.cyan().with_alpha(150));
        }
        if focused {
            canvas.outline(trect, 8.0, 2.0, theme.cyan());
        }

        let bg_opaque = if active {
            pill_l.lerp(pill_r, 0.5).blend_over(parent_bg)
        } else {
            theme
                .palette
                .surface_2
                .with_alpha(120)
                .blend_over(parent_bg)
        };
        let fg = if active || focused {
            safe_ink(theme.palette.text_primary, bg_opaque, &theme.palette)
        } else {
            safe_ink(theme.palette.text_secondary, bg_opaque, &theme.palette)
        };
        draw_fitted_face(
            canvas,
            [tx + 3.0, rect[1] + 2.0, (tw - 6.0).max(0.0), rect[3] - 4.0],
            font_size,
            if active { Face::Bold } else { Face::Regular },
            fg,
            TextAlign::Center,
            labels[idx],
        );

        canvas.tag_element(
            tab_ids[idx],
            ElementRole::Tab,
            labels[idx],
            trect,
            focused,
            true,
            Some(fg),
            Some(bg_opaque),
        );
    }
}

/// Computes the maximum column count `<= desired` that guarantees every item stays `>= min_w` px.
fn fit_cols(width: f32, desired: usize, gap: f32, min_w: f32) -> usize {
    if desired <= 1 || width <= min_w {
        return 1;
    }
    let raw = ((width + gap) / (min_w + gap)).floor();
    let max_fit = if raw.is_finite() && raw >= 1.0 {
        raw as usize
    } else {
        1
    };
    desired.min(max_fit).max(1)
}

/// Renders the complete scrollable Quick Session Rail section (HUD mode, Display & Capture, Live
/// Pipelines, Primary Workspace Apps/Files cards, Quick Tools, conditional MPRIS deck, and
/// landscape Display Topology) with zero dropped controls, returning the ending Y coordinate.
fn draw_mobile_quick_rail_section(
    canvas: &mut Canvas,
    ctx: &PulseCtx<'_>,
    panel_bg: Color,
    x: f32,
    start_y: f32,
    w: f32,
    is_landscape: bool,
) -> f32 {
    let state = ctx.state;
    let theme = &ctx.theme;
    let card_bg = theme.card_opaque();
    let card_pad = 8.0_f32;
    let kicker_h = 14.0_f32;
    let card_gap = 8.0_f32;
    let btn_h = ctx.btn_h();
    let min_item_w = if ctx.metrics.touch {
        TOUCH_MIN_PX
    } else {
        44.0
    };
    let cw = (w - card_pad * 2.0).max(0.0);
    let cx = x + card_pad;
    let mut y = start_y;

    // Card 1: Quick Session (HUD Mode + Display & Capture + Live Pipelines).
    let cap_items = build_display_capture_items(ctx, true);
    let cap_cols = fit_cols(cw, 3, GAP, min_item_w);
    let cap_rows = cap_items.len().div_ceil(cap_cols);
    let cap_h = if cap_items.is_empty() {
        0.0
    } else {
        (cap_rows as f32) * btn_h + ((cap_rows.saturating_sub(1)) as f32) * GAP
    };

    let pipe_tiles = collect_pipeline_tiles(ctx);
    let pipe_cols = if pipe_tiles.is_empty() {
        1
    } else {
        fit_cols(cw, pipe_tiles.len(), 5.0, min_item_w)
    };
    let pipe_rows = pipe_tiles.len().div_ceil(pipe_cols);
    let tile_h = if ctx.metrics.touch {
        TOUCH_MIN_PX
    } else {
        44.0
    };
    let pipe_h = if pipe_tiles.is_empty() {
        0.0
    } else {
        (pipe_rows as f32) * tile_h + ((pipe_rows.saturating_sub(1)) as f32) * GAP
    };

    let mut session_inner_h = kicker_h + 6.0 + btn_h;
    if cap_h > 0.0 {
        session_inner_h += GAP + cap_h;
    }
    if pipe_h > 0.0 {
        session_inner_h += GAP + pipe_h;
    }
    let session_card_h = card_pad * 2.0 + session_inner_h;
    draw_section_card(canvas, theme, [x, y, w, session_card_h]);

    let badge_txt = format!(
        "{} · {:.0} FPS",
        transport_label(state.snapshot.transport),
        live_fps(state)
    );
    let mut sy = y + card_pad;
    ui_kit::section_kicker(
        canvas,
        [cx, sy, cw, kicker_h],
        "QUICK SESSION RAIL",
        Some((&badge_txt, theme.pink_hi)),
        safe_ink(theme.palette.text_secondary, card_bg, &theme.palette),
    );
    sy += kicker_h + 6.0;

    // Row 1: Direct 3-way Stats Overlay (`set:stats_overlay:0|1|2`).
    let stats_items = build_stats_overlay_items(state);
    draw_action_row(
        canvas,
        ctx,
        card_bg,
        [cx, sy, cw, btn_h],
        &stats_items,
        10.5,
    );
    sy += btn_h + GAP;

    // Row 2: ALL Display & Capture buttons cleanly wrapped (zero truncation).
    if !cap_items.is_empty() {
        draw_action_grid(
            canvas,
            ctx,
            card_bg,
            [cx, sy, cw, cap_h],
            &cap_items,
            cap_cols,
            btn_h,
            10.0,
        );
        sy += cap_h + GAP;
    }

    // Row 3: ALL Live Pipeline tiles cleanly wrapped (`>= 48px` on touch).
    if !pipe_tiles.is_empty() {
        draw_pipeline_tiles_grid(
            canvas,
            ctx,
            card_bg,
            [cx, sy, cw, pipe_h],
            &pipe_tiles,
            pipe_cols,
            tile_h,
        );
    }
    y += session_card_h + card_gap;

    // Primary Workspace Cards (`Apps` & `Files`) right below Live Pipelines.
    let drew_primary_ws = has_primary_workspace_cards(ctx.flags);
    if drew_primary_ws {
        let ws_h = if ctx.metrics.touch { 54.0 } else { 50.0 };
        draw_workspace_primary_cards(canvas, ctx, panel_bg, [x, y, w, ws_h]);
        y += ws_h + card_gap;
    }

    // Card 2: Quick Tools (ALL tools cleanly wrapped, zero truncation).
    let tools_items = build_quick_tools_items(ctx, true, !drew_primary_ws);
    if !tools_items.is_empty() {
        let tools_cols = fit_cols(cw, 3, GAP, min_item_w);
        let tools_rows = tools_items.len().div_ceil(tools_cols);
        let tools_body_h =
            (tools_rows as f32) * btn_h + ((tools_rows.saturating_sub(1)) as f32) * GAP;
        let tools_card_h = card_pad * 2.0 + kicker_h + 6.0 + tools_body_h;
        draw_section_card(canvas, theme, [x, y, w, tools_card_h]);
        ui_kit::section_kicker(
            canvas,
            [cx, y + card_pad, cw, kicker_h],
            "QUICK TOOLS",
            Some(("Session", theme.palette.text_muted)),
            safe_ink(theme.palette.text_secondary, card_bg, &theme.palette),
        );
        draw_action_grid(
            canvas,
            ctx,
            card_bg,
            [cx, y + card_pad + kicker_h + 6.0, cw, tools_body_h],
            &tools_items,
            tools_cols,
            btn_h,
            10.0,
        );
        y += tools_card_h + card_gap;
    }

    // Card 3: Conditional MPRIS Media Deck ONLY when `r.media && state.media_player.is_some()`.
    if ctx.flags.media
        && let Some(media) = state.media_player.as_ref()
    {
        let vol_h = btn_h;
        let mpris_btn_h = btn_h;
        let show_seek = media.can_seek && media.length_secs > 0.0 && !ctx.metrics.touch;
        let media_card_h = card_pad * 2.0
            + kicker_h
            + 5.0
            + vol_h
            + 6.0
            + 20.0
            + mpris_btn_h
            + 4.0
            + if show_seek { 20.0 } else { 0.0 };
        draw_audio_and_mpris_card(
            canvas,
            ctx,
            [x, y, w, media_card_h],
            vol_h,
            mpris_btn_h,
            media,
            show_seek,
        );
        y += media_card_h + card_gap;
    }

    // Card 4: Display Topology summary in landscape left column.
    if is_landscape {
        let topo_h = 74.0;
        draw_display_topology_card(canvas, ctx, [x, y, w, topo_h]);
        y += topo_h + card_gap;
    }

    (y - card_gap).max(start_y)
}

/// Renders the complete unconditional active tab inside the scrollable mobile sheet, returning
/// the ending Y coordinate so `canvas.register_scroll_area("shell", ...)` receives the exact
/// total scrollable content height.
#[expect(
    clippy::too_many_arguments,
    reason = "scrollable mobile tab dispatcher receives canvas, ctx, backing bg, x/y origin, width, active tab, and orientation flag"
)]
fn draw_mobile_active_tab_section(
    canvas: &mut Canvas,
    ctx: &PulseCtx<'_>,
    panel_bg: Color,
    x: f32,
    start_y: f32,
    w: f32,
    active_tab: usize,
    is_landscape: bool,
) -> f32 {
    match active_tab {
        0 => draw_mobile_video_tab(canvas, ctx, x, start_y, w),
        1 => draw_mobile_display_tab(canvas, ctx, x, start_y, w, is_landscape),
        2 => draw_mobile_audio_tab(canvas, ctx, x, start_y, w),
        3 => draw_mobile_tools_tab(canvas, ctx, x, start_y, w),
        _ => draw_mobile_telemetry_tab(canvas, ctx, panel_bg, x, start_y, w),
    }
}

/// Renders Tab 0 (`Video`) unconditionally inside the scrollable mobile sheet: ALL activity
/// presets, transport chips, encoder dropdown, ALL encoder chips wrapped cleanly (3 + 2, zero
/// empty holes), rate control chips, ALL sliders, and ALL color/turbo/paint-over toggles.
fn draw_mobile_video_tab(
    canvas: &mut Canvas,
    ctx: &PulseCtx<'_>,
    x: f32,
    start_y: f32,
    w: f32,
) -> f32 {
    let state = ctx.state;
    let theme = &ctx.theme;
    let card_bg = theme.card_opaque();
    let card_pad = 8.0_f32;
    let kicker_h = 14.0_f32;
    let card_gap = 8.0_f32;
    let row_h = ctx.btn_h();
    let chip_h = ctx.btn_h();
    let slider_h = if ctx.metrics.touch {
        TOUCH_MIN_PX
    } else {
        38.0
    };
    let min_item_w = if ctx.metrics.touch {
        TOUCH_MIN_PX
    } else {
        44.0
    };
    let font_size = if ctx.metrics.touch { 11.5 } else { 10.5 };
    let cx = x + card_pad;
    let cw = (w - card_pad * 2.0).max(0.0);
    let mut y = start_y;

    // 1. 1-Click Activity Profiles (`preset:*`).
    if !state.presets.presets.is_empty() {
        let preset_items: Vec<ActionItem> = state
            .presets
            .presets
            .iter()
            .take(4)
            .map(|preset| ActionItem {
                id: format!("preset:{}", preset.id),
                label: preset.label.clone(),
                role: ElementRole::Chip,
                active: state.active_preset_id.as_deref() == Some(preset.id.as_str()),
                danger: false,
                emerald: false,
                icon: None,
            })
            .collect();
        let p_desired = if cw >= 350.0 {
            preset_items.len().min(4)
        } else {
            2
        };
        let p_cols = fit_cols(cw, p_desired, GAP, min_item_w);
        let p_rows = preset_items.len().div_ceil(p_cols);
        let p_grid_h = (p_rows as f32) * chip_h + ((p_rows.saturating_sub(1)) as f32) * GAP;
        let p_card_h = card_pad * 2.0 + kicker_h + 6.0 + p_grid_h;
        draw_section_card(canvas, theme, [x, y, w, p_card_h]);
        ui_kit::section_kicker(
            canvas,
            [cx, y + card_pad, cw, kicker_h],
            "1-CLICK ACTIVITY PROFILES",
            Some(("Presets", theme.palette.text_muted)),
            safe_ink(theme.palette.text_secondary, card_bg, &theme.palette),
        );
        draw_action_grid(
            canvas,
            ctx,
            card_bg,
            [cx, y + card_pad + kicker_h + 6.0, cw, p_grid_h],
            &preset_items,
            p_cols,
            chip_h,
            10.5,
        );
        y += p_card_h + card_gap;
    }

    // 2. Codec & Stream Pipeline Card (Transport + Encoder Dropdown + ALL Encoder Chips +
    //    Rate Control + ALL Sliders).
    let active_encoder = state
        .settings
        .resolve("encoder", &ctx.cond)
        .value
        .as_str()
        .unwrap_or("h264enc")
        .to_owned();
    let is_jpeg = active_encoder.eq_ignore_ascii_case("jpeg");
    let show_transport = ctx.flags.enable_dual_mode;
    let show_encoder = state.is_setting_visible("encoder");
    let encoders = state.allowed_encoders();
    let enc_cols = fit_cols(cw, 3, GAP, min_item_w);
    let enc_rows = if show_encoder && !encoders.is_empty() {
        encoders.len().div_ceil(enc_cols)
    } else {
        0
    };
    let enc_grid_h = if enc_rows > 0 {
        (enc_rows as f32) * chip_h + ((enc_rows.saturating_sub(1)) as f32) * GAP
    } else {
        0.0
    };
    let rate_controls = state.allowed_rate_controls();
    let show_rate_control = ctx.flags.enable_rate_control
        && !is_jpeg
        && state.is_setting_visible("rate_control_mode")
        && !rate_controls.is_empty();
    let show_bitrate = state.is_setting_visible("video_bitrate") && !is_jpeg;
    let show_fps = state.is_setting_visible("framerate");
    let show_crf = state.is_setting_visible("video_crf") && !is_jpeg;
    let show_jpeg_q = is_jpeg
        && state.snapshot.transport == TransportKind::WebSockets
        && state.is_setting_visible("jpeg_quality");

    let mut row_heights: Vec<f32> = Vec::with_capacity(8);
    if show_transport {
        row_heights.push(chip_h);
    }
    if show_encoder {
        row_heights.push(row_h);
        if enc_grid_h > 0.0 {
            row_heights.push(enc_grid_h);
        }
    }
    if show_rate_control {
        row_heights.push(chip_h);
    }
    if show_bitrate {
        row_heights.push(slider_h);
    }
    if show_fps {
        row_heights.push(slider_h);
    }
    if show_crf {
        row_heights.push(slider_h);
    }
    if show_jpeg_q {
        row_heights.push(slider_h);
    }

    if !row_heights.is_empty() {
        let mut inner_h = kicker_h + 6.0;
        for (idx, h) in row_heights.iter().copied().enumerate() {
            if idx > 0 {
                inner_h += GAP;
            }
            inner_h += h;
        }
        let card_a_h = card_pad * 2.0 + inner_h;
        draw_section_card(canvas, theme, [x, y, w, card_a_h]);

        let mut cy = y + card_pad;
        let tag = if show_transport {
            Some(("DUAL-MODE", theme.cyan()))
        } else {
            Some((transport_label(state.snapshot.transport), theme.cyan()))
        };
        ui_kit::section_kicker(
            canvas,
            [cx, cy, cw, kicker_h],
            "CODEC & STREAM PIPELINE",
            tag,
            safe_ink(theme.palette.text_secondary, card_bg, &theme.palette),
        );
        cy += kicker_h + 6.0;

        if show_transport {
            let transport_items = [
                ActionItem {
                    id: "set:transport:websockets".to_owned(),
                    label: "WebSockets".to_owned(),
                    role: ElementRole::Chip,
                    active: state.snapshot.transport == TransportKind::WebSockets,
                    danger: false,
                    emerald: false,
                    icon: None,
                },
                ActionItem {
                    id: "set:transport:webrtc".to_owned(),
                    label: "WebRTC".to_owned(),
                    role: ElementRole::Chip,
                    active: state.snapshot.transport == TransportKind::WebRtc,
                    danger: false,
                    emerald: false,
                    icon: None,
                },
            ];
            draw_action_row(
                canvas,
                ctx,
                card_bg,
                [cx, cy, cw, chip_h],
                &transport_items,
                10.5,
            );
            cy += chip_h + GAP;
        }

        if show_encoder {
            draw_dropdown_trigger_row(
                canvas,
                ctx,
                card_bg,
                [cx, cy, cw, row_h],
                "dropdown:open:encoder",
                "Video Encoder",
                &encoder_display_name(&active_encoder),
                font_size,
            );
            cy += row_h + GAP;

            if !encoders.is_empty() {
                let enc_items: Vec<ActionItem> = encoders
                    .iter()
                    .map(|enc| ActionItem {
                        id: format!("set:encoder:{enc}"),
                        label: encoder_chip_name(enc),
                        role: ElementRole::Chip,
                        active: active_encoder.eq_ignore_ascii_case(enc),
                        danger: false,
                        emerald: false,
                        icon: None,
                    })
                    .collect();
                draw_action_grid(
                    canvas,
                    ctx,
                    card_bg,
                    [cx, cy, cw, enc_grid_h],
                    &enc_items,
                    enc_cols,
                    chip_h,
                    10.5,
                );
                cy += enc_grid_h + GAP;
            }
        }

        if show_rate_control {
            let rc_resolved = state.settings.resolve("rate_control_mode", &ctx.cond);
            let cur_rc = rc_resolved.value.as_str().unwrap_or("cbr");
            let rc_items: Vec<ActionItem> = rate_controls
                .into_iter()
                .map(|mode| {
                    let lbl = match mode.as_str() {
                        "cbr" => "CBR · Bitrate",
                        "crf" => "CRF · Quality",
                        "vbr" => "VBR · Variable",
                        other => other,
                    };
                    ActionItem {
                        id: format!("set:rate_control_mode:{mode}"),
                        label: lbl.to_owned(),
                        role: ElementRole::Chip,
                        active: cur_rc.eq_ignore_ascii_case(&mode),
                        danger: false,
                        emerald: false,
                        icon: None,
                    }
                })
                .collect();
            draw_action_row(canvas, ctx, card_bg, [cx, cy, cw, chip_h], &rc_items, 10.0);
            cy += chip_h + GAP;
        }

        if show_bitrate {
            let kbps = state
                .settings
                .resolve("video_bitrate", &ctx.cond)
                .value
                .as_f64()
                .unwrap_or(8_000.0);
            let val_str = if kbps >= 1000.0 {
                format!("{:.1} Mbps", kbps / 1000.0)
            } else {
                format!("{kbps:.0} kbps")
            };
            draw_slider_row(
                canvas,
                ctx,
                card_bg,
                [cx, cy, cw, slider_h],
                "control:video.bitrate",
                "Video Bitrate",
                &val_str,
                widgets::slider_fraction_for_setting("video_bitrate", state),
                font_size,
            );
            cy += slider_h + GAP;
        }

        if show_fps {
            let fps = state
                .settings
                .resolve("framerate", &ctx.cond)
                .value
                .as_f64()
                .unwrap_or(60.0);
            let val_str = format!("{fps:.0} fps");
            draw_slider_row(
                canvas,
                ctx,
                card_bg,
                [cx, cy, cw, slider_h],
                "control:video.framerate",
                "Target Framerate",
                &val_str,
                widgets::slider_fraction_for_setting("framerate", state),
                font_size,
            );
            cy += slider_h + GAP;
        }

        if show_crf {
            let crf = state
                .settings
                .resolve("video_crf", &ctx.cond)
                .value
                .as_f64()
                .unwrap_or(25.0);
            let val_str = format!("CRF {crf:.0}");
            draw_slider_row(
                canvas,
                ctx,
                card_bg,
                [cx, cy, cw, slider_h],
                "control:video.crf",
                "Quality (CRF)",
                &val_str,
                widgets::slider_fraction_for_setting("video_crf", state),
                font_size,
            );
            cy += slider_h + GAP;
        }

        if show_jpeg_q {
            let jq = state
                .settings
                .resolve("jpeg_quality", &ctx.cond)
                .value
                .as_f64()
                .unwrap_or(40.0);
            let val_str = format!("{jq:.0}%");
            draw_slider_row(
                canvas,
                ctx,
                card_bg,
                [cx, cy, cw, slider_h],
                "control:video.jpeg_quality",
                "JPEG Quality",
                &val_str,
                widgets::slider_fraction_for_setting("jpeg_quality", state),
                font_size,
            );
        }

        y += card_a_h + card_gap;
    }

    // 3. Color, Turbo & Still Refinement Card (ALL visible toggles unconditionally).
    let visible_toggles = visible_video_toggles(state);
    if !visible_toggles.is_empty() {
        let tog_cols: usize = if !ctx.metrics.touch && cw >= 380.0 {
            2
        } else {
            1
        };
        let tog_rows = visible_toggles.len().div_ceil(tog_cols);
        let grid_h = (tog_rows as f32) * row_h + ((tog_rows.saturating_sub(1)) as f32) * GAP;
        let card_b_h = card_pad * 2.0 + kicker_h + 6.0 + grid_h;
        draw_section_card(canvas, theme, [x, y, w, card_b_h]);

        let mut by = y + card_pad;
        ui_kit::section_kicker(
            canvas,
            [cx, by, cw, kicker_h],
            "COLOR, TURBO & STILL REFINEMENT",
            Some(("Live Knobs", theme.palette.text_muted)),
            safe_ink(theme.palette.text_secondary, card_bg, &theme.palette),
        );
        by += kicker_h + 6.0;

        let col_w = if tog_cols == 2 {
            ((cw - GAP) * 0.5).floor().max(1.0)
        } else {
            cw
        };
        for chunk in visible_toggles.chunks(tog_cols) {
            if tog_cols == 2 && chunk.len() == 2 {
                for (c_idx, &(id, key, label)) in chunk.iter().enumerate() {
                    let cx_i = cx + (c_idx as f32) * (col_w + GAP);
                    let cw_i = if c_idx == 1 {
                        (cx + cw - cx_i).max(col_w)
                    } else {
                        col_w
                    };
                    let is_on = state
                        .settings
                        .resolve(key, &ctx.cond)
                        .value
                        .as_bool()
                        .unwrap_or(false);
                    draw_toggle_row(
                        canvas,
                        ctx,
                        card_bg,
                        [cx_i, by, cw_i, row_h],
                        id,
                        key,
                        label,
                        is_on,
                        font_size,
                    );
                }
            } else if let Some(&(id, key, label)) = chunk.first() {
                let is_on = state
                    .settings
                    .resolve(key, &ctx.cond)
                    .value
                    .as_bool()
                    .unwrap_or(false);
                draw_toggle_row(
                    canvas,
                    ctx,
                    card_bg,
                    [cx, by, cw, row_h],
                    id,
                    key,
                    label,
                    is_on,
                    font_size,
                );
            }
            by += row_h + GAP;
        }
        y += card_b_h + card_gap;
    }

    (y - card_gap).max(start_y)
}

/// Renders Tab 1 (`Display`) unconditionally inside the scrollable mobile sheet.
fn draw_mobile_display_tab(
    canvas: &mut Canvas,
    ctx: &PulseCtx<'_>,
    x: f32,
    start_y: f32,
    w: f32,
    is_landscape: bool,
) -> f32 {
    let state = ctx.state;
    let theme = &ctx.theme;
    let card_bg = theme.card_opaque();
    let card_pad = 8.0_f32;
    let kicker_h = 14.0_f32;
    let card_gap = 8.0_f32;
    let row_h = ctx.btn_h();
    let font_size = if ctx.metrics.touch { 11.5 } else { 10.5 };
    let cx = x + card_pad;
    let cw = (w - card_pad * 2.0).max(0.0);
    let mut y = start_y;

    let show_second = !ctx.flags.is_secondary_display && ctx.flags.second_screen;
    let show_dpi = state.is_setting_visible("scaling_dpi");
    let show_res = state.is_setting_visible("manual_resolution");
    let is_mobile_cap = state.snapshot.capabilities.is_mobile;
    let all_toggles: [(&str, &str, &str, bool); 8] = [
        (
            "control:display.hidpi",
            "use_css_scaling",
            "HiDPI / CSS Scaling",
            true,
        ),
        (
            "control:display.scale_locally",
            "scaleLocallyManual",
            "Scale Locally",
            true,
        ),
        (
            "control:display.anti_aliasing",
            "anti_aliasing",
            "Anti-Aliasing",
            true,
        ),
        (
            "control:display.force_aligned_resolution",
            "force_aligned_resolution",
            "Aligned Resolution",
            true,
        ),
        (
            "control:display.hide_on_blur",
            "hide_on_blur",
            "Hide Cursor on Blur",
            !is_mobile_cap,
        ),
        (
            "control:input.raw_pointer_motion",
            "raw_pointer_motion",
            "Raw Pointer Motion",
            !is_mobile_cap,
        ),
        (
            "control:input.browser_cursors",
            "use_browser_cursors",
            "Native Cursor Styles",
            true,
        ),
        (
            "control:input.trackpad_mode",
            "trackpad_mode",
            "Trackpad Mode",
            ctx.flags.trackpad,
        ),
    ];
    let visible_toggles: Vec<(&str, &str, &str)> = all_toggles
        .into_iter()
        .filter(|&(_, key, _, cap_ok)| cap_ok && state.is_setting_visible(key))
        .map(|(id, key, label, _)| (id, key, label))
        .collect();

    let total_rows = usize::from(show_second)
        + usize::from(show_dpi)
        + usize::from(show_res)
        + visible_toggles.len();
    if total_rows > 0 {
        let rows_h = (total_rows as f32) * row_h + ((total_rows.saturating_sub(1)) as f32) * GAP;
        let card_h = card_pad * 2.0 + kicker_h + 6.0 + rows_h;
        draw_section_card(canvas, theme, [x, y, w, card_h]);
        let mut cy = y + card_pad;
        ui_kit::section_kicker(
            canvas,
            [cx, cy, cw, kicker_h],
            "DISPLAY & INPUT PIPELINE",
            Some(("Per-Display", theme.cyan())),
            safe_ink(theme.palette.text_secondary, card_bg, &theme.palette),
        );
        cy += kicker_h + 6.0;

        if show_second {
            draw_pill_button(
                canvas,
                ctx,
                card_bg,
                [cx, cy, cw, row_h],
                "display2:open_picker",
                "Add Second Display",
                PillStyle {
                    role: ElementRole::Button,
                    focused: ctx.focused_id == Some("display2:open_picker"),
                    active: true,
                    danger: false,
                    emerald: false,
                    icon: Some(icons::ui::MONITOR),
                    font_size: 11.0,
                },
            );
            cy += row_h + GAP;
        }
        if show_dpi {
            let dpi = state
                .settings
                .resolve("scaling_dpi", &ctx.cond)
                .value
                .as_u64()
                .unwrap_or(96);
            let pct = ((dpi as f64 / 96.0) * 100.0).round() as u32;
            let val = format!("{pct}% ({dpi} DPI)");
            draw_dropdown_trigger_row(
                canvas,
                ctx,
                card_bg,
                [cx, cy, cw, row_h],
                "dropdown:open:scaling_dpi",
                "Desktop Scaling",
                &val,
                font_size,
            );
            cy += row_h + GAP;
        }
        if show_res {
            let manual = state
                .settings
                .resolve("manual_resolution", &ctx.cond)
                .value
                .as_bool()
                .unwrap_or(false);
            let val = if manual {
                let mw = state
                    .settings
                    .resolve("manual_width", &ctx.cond)
                    .value
                    .as_u64()
                    .unwrap_or(1920);
                let mh = state
                    .settings
                    .resolve("manual_height", &ctx.cond)
                    .value
                    .as_u64()
                    .unwrap_or(1080);
                format!("{mw}x{mh}")
            } else {
                "Match Window".to_owned()
            };
            draw_dropdown_trigger_row(
                canvas,
                ctx,
                card_bg,
                [cx, cy, cw, row_h],
                "dropdown:open:resolution",
                "Resolution",
                &val,
                font_size,
            );
            cy += row_h + GAP;
        }
        for (id, key, label) in visible_toggles {
            let is_on = state
                .settings
                .resolve(key, &ctx.cond)
                .value
                .as_bool()
                .unwrap_or(false);
            draw_toggle_row(
                canvas,
                ctx,
                card_bg,
                [cx, cy, cw, row_h],
                id,
                key,
                label,
                is_on,
                font_size,
            );
            cy += row_h + GAP;
        }
        y += card_h + card_gap;
    }

    if state.show_grab_shortcut_selector() {
        let chip_h = if ctx.metrics.touch {
            TOUCH_MIN_PX
        } else {
            28.0
        };
        let cols: usize = if cw >= 390.0 {
            4
        } else if cw >= 180.0 {
            2
        } else {
            1
        };
        let rows = GRAB_SHORTCUT_PRESETS.len().div_ceil(cols);
        let grid_h = (rows as f32) * chip_h + (rows.saturating_sub(1) as f32) * GAP;
        let card_h = card_pad * 2.0 + kicker_h + 6.0 + grid_h;
        draw_section_card(canvas, theme, [x, y, w, card_h]);
        let mut cy = y + card_pad;
        let badge = state.grab_shortcut_badge();
        ui_kit::section_kicker(
            canvas,
            [cx, cy, cw, kicker_h],
            "GRAB / RELEASE HOTKEY",
            Some((&badge, safe_ink(theme.cyan(), card_bg, &theme.palette))),
            safe_ink(theme.palette.text_secondary, card_bg, &theme.palette),
        );
        cy += kicker_h + 6.0;
        for chunk in GRAB_SHORTCUT_PRESETS.chunks(cols) {
            let n = chunk.len();
            let item_w = ((cw - GAP * (n.saturating_sub(1) as f32)) / (n as f32)).max(1.0);
            for (c_idx, &preset) in chunk.iter().enumerate() {
                let bx = cx + (c_idx as f32) * (item_w + GAP);
                let bw = if c_idx + 1 == n {
                    (cx + cw - bx).max(item_w)
                } else {
                    item_w
                };
                let btn_id = format!("set:grab_shortcut:{preset}");
                draw_pill_button(
                    canvas,
                    ctx,
                    card_bg,
                    [bx, cy, bw, chip_h],
                    &btn_id,
                    preset,
                    PillStyle {
                        role: ElementRole::Chip,
                        focused: ctx.focused_id == Some(btn_id.as_str()),
                        active: state.is_grab_shortcut_preset_active(preset),
                        danger: false,
                        emerald: false,
                        icon: None,
                        font_size: if ctx.metrics.touch { 11.0 } else { 10.0 },
                    },
                );
            }
            cy += chip_h + GAP;
        }
        y += card_h + card_gap;
    }

    if !is_landscape {
        let topo_h = 74.0;
        draw_display_topology_card(canvas, ctx, [x, y, w, topo_h]);
        y += topo_h + card_gap;
    }

    (y - card_gap).max(start_y)
}

/// Renders Tab 2 (`Audio`) unconditionally inside the scrollable mobile sheet.
fn draw_mobile_audio_tab(
    canvas: &mut Canvas,
    ctx: &PulseCtx<'_>,
    x: f32,
    start_y: f32,
    w: f32,
) -> f32 {
    let state = ctx.state;
    let theme = &ctx.theme;
    let card_bg = theme.card_opaque();
    let card_pad = 8.0_f32;
    let kicker_h = 14.0_f32;
    let row_h = ctx.btn_h();
    let slider_h = if ctx.metrics.touch {
        TOUCH_MIN_PX
    } else {
        40.0
    };
    let font_size = if ctx.metrics.touch { 11.5 } else { 10.5 };
    let cx = x + card_pad;
    let cw = (w - card_pad * 2.0).max(0.0);

    let show_bitrate = state.is_setting_visible("audio_bitrate");
    let show_webcam = ctx.flags.webcam_toggle && state.is_setting_visible("webcam_encoder");

    let mut heights: Vec<f32> = Vec::with_capacity(6);
    if show_bitrate {
        heights.push(slider_h);
    }
    heights.push(slider_h); // Stream Volume.
    heights.push(row_h); // Audio Output.
    heights.push(row_h); // Audio Input.
    heights.push(row_h); // Mute.
    if show_webcam {
        heights.push(row_h);
    }

    let mut inner_h = kicker_h + 6.0;
    for (idx, h) in heights.iter().copied().enumerate() {
        if idx > 0 {
            inner_h += GAP;
        }
        inner_h += h;
    }
    let card_h = card_pad * 2.0 + inner_h;
    draw_section_card(canvas, theme, [x, start_y, w, card_h]);

    let mut cy = start_y + card_pad;
    ui_kit::section_kicker(
        canvas,
        [cx, cy, cw, kicker_h],
        "AUDIO & DEVICE PIPELINE",
        Some(("Opus / WebAudio", theme.pink_hi)),
        safe_ink(theme.palette.text_secondary, card_bg, &theme.palette),
    );
    cy += kicker_h + 6.0;

    if show_bitrate {
        let bps = state
            .settings
            .resolve("audio_bitrate", &ctx.cond)
            .value
            .as_f64()
            .unwrap_or(128_000.0);
        let kbps = if bps > 1024.0 { bps / 1000.0 } else { bps };
        let val_str = format!("{kbps:.0} kbps");
        draw_slider_row(
            canvas,
            ctx,
            card_bg,
            [cx, cy, cw, slider_h],
            "control:audio.bitrate",
            "Audio Bitrate",
            &val_str,
            widgets::slider_fraction_for_setting("audio_bitrate", state),
            font_size,
        );
        cy += slider_h + GAP;
    }

    let vol_frac = widgets::slider_fraction_for_setting("audio_volume", state);
    let vol_str = format!("{:.0}%", (vol_frac * 100.0).round());
    draw_slider_row(
        canvas,
        ctx,
        card_bg,
        [cx, cy, cw, slider_h],
        "control:audio.volume",
        "Stream Volume",
        &vol_str,
        vol_frac,
        font_size,
    );
    cy += slider_h + GAP;

    let out_lbl = resolve_audio_device_label(
        &state.audio_devices.outputs,
        &state.audio_devices.selected_output,
    );
    draw_dropdown_trigger_row(
        canvas,
        ctx,
        card_bg,
        [cx, cy, cw, row_h],
        "dropdown:open:audio_output",
        "Audio Output",
        &out_lbl,
        font_size,
    );
    cy += row_h + GAP;

    let in_lbl = resolve_audio_device_label(
        &state.audio_devices.inputs,
        &state.audio_devices.selected_input,
    );
    draw_dropdown_trigger_row(
        canvas,
        ctx,
        card_bg,
        [cx, cy, cw, row_h],
        "dropdown:open:audio_input",
        "Audio Input",
        &in_lbl,
        font_size,
    );
    cy += row_h + GAP;

    let muted = state
        .settings
        .resolve("audio.mute", &ctx.cond)
        .value
        .as_bool()
        .unwrap_or(false);
    draw_toggle_row(
        canvas,
        ctx,
        card_bg,
        [cx, cy, cw, row_h],
        "control:audio.mute",
        "audio.mute",
        "Mute Stream Audio",
        muted,
        font_size,
    );
    cy += row_h + GAP;

    if show_webcam {
        let wenc = state
            .settings
            .resolve("webcam_encoder", &ctx.cond)
            .value
            .as_str()
            .unwrap_or("auto")
            .to_uppercase();
        draw_dropdown_trigger_row(
            canvas,
            ctx,
            card_bg,
            [cx, cy, cw, row_h],
            "dropdown:open:webcam_encoder",
            "Webcam Codec",
            &wenc,
            font_size,
        );
    }

    start_y + card_h
}

/// Renders Tab 3 (`Tools`) unconditionally inside the scrollable mobile sheet.
fn draw_mobile_tools_tab(
    canvas: &mut Canvas,
    ctx: &PulseCtx<'_>,
    x: f32,
    start_y: f32,
    w: f32,
) -> f32 {
    let state = ctx.state;
    let theme = &ctx.theme;
    let card_bg = theme.card_opaque();
    let card_pad = 8.0_f32;
    let kicker_h = 14.0_f32;
    let card_gap = 8.0_f32;
    let row_h = ctx.btn_h();
    let chip_h = ctx.btn_h();
    let min_item_w = if ctx.metrics.touch {
        TOUCH_MIN_PX
    } else {
        44.0
    };
    let font_size = if ctx.metrics.touch { 11.5 } else { 10.5 };
    let cx = x + card_pad;
    let cw = (w - card_pad * 2.0).max(0.0);
    let mut y = start_y;

    // 1. Appearance & Theme Card.
    let active_idx = active_translucency_index(state.translucency);
    let trans_items: Vec<ActionItem> = TRANSLUCENCY_TIERS
        .iter()
        .map(|&(id, lbl, idx)| ActionItem {
            id: id.to_owned(),
            label: lbl.to_owned(),
            role: ElementRole::Chip,
            active: active_idx == idx,
            danger: false,
            emerald: false,
            icon: None,
        })
        .collect();
    let trans_cols = fit_cols(cw, 4, GAP, min_item_w);
    let trans_rows = trans_items.len().div_ceil(trans_cols);
    let trans_h = (trans_rows as f32) * chip_h + ((trans_rows.saturating_sub(1)) as f32) * GAP;

    let can_switch = state.shell_policy.can_switch();
    let shell_items: Vec<ActionItem> = if can_switch {
        state
            .shell_policy
            .normalized()
            .allowed
            .into_iter()
            .map(|shell| ActionItem {
                id: format!("shell:{}", shell.as_str()),
                label: shell_display_name(shell, cw < 320.0).to_owned(),
                role: ElementRole::Chip,
                active: state.active_shell == shell,
                danger: false,
                emerald: false,
                icon: None,
            })
            .collect()
    } else {
        Vec::new()
    };
    let shell_cols = fit_cols(cw, shell_items.len().max(1), GAP, min_item_w);
    let shell_rows = shell_items.len().div_ceil(shell_cols);
    let shell_h = if shell_items.is_empty() {
        0.0
    } else {
        (shell_rows as f32) * chip_h + ((shell_rows.saturating_sub(1)) as f32) * GAP
    };

    let mut app_inner_h = kicker_h + 6.0 + trans_h + GAP + row_h;
    if shell_h > 0.0 {
        app_inner_h += GAP + shell_h;
    }
    let app_card_h = card_pad * 2.0 + app_inner_h;
    draw_section_card(canvas, theme, [x, y, w, app_card_h]);
    let mut ay = y + card_pad;
    ui_kit::section_kicker(
        canvas,
        [cx, ay, cw, kicker_h],
        "APPEARANCE & THEME",
        Some((
            if state.theme_dark { "Dark" } else { "Light" },
            theme.palette.text_muted,
        )),
        safe_ink(theme.palette.text_secondary, card_bg, &theme.palette),
    );
    ay += kicker_h + 6.0;
    draw_action_grid(
        canvas,
        ctx,
        card_bg,
        [cx, ay, cw, trans_h],
        &trans_items,
        trans_cols,
        chip_h,
        10.0,
    );
    ay += trans_h + GAP;
    draw_toggle_row(
        canvas,
        ctx,
        card_bg,
        [cx, ay, cw, row_h],
        "theme:toggle",
        "theme_dark",
        if state.theme_dark {
            "Dark Theme"
        } else {
            "Light Theme"
        },
        state.theme_dark,
        font_size,
    );
    ay += row_h + GAP;
    if !shell_items.is_empty() {
        draw_action_grid(
            canvas,
            ctx,
            card_bg,
            [cx, ay, cw, shell_h],
            &shell_items,
            shell_cols,
            chip_h,
            10.0,
        );
    }
    y += app_card_h + card_gap;

    // 2. Gamepads & Live Input Card.
    if ctx.flags.gamepads {
        let has_pads = !state.live_gamepads.is_empty();
        let viz_h = if has_pads { 86.0 } else { 44.0 };
        let gp_card_h = card_pad * 2.0 + kicker_h + 6.0 + chip_h + 6.0 + viz_h;
        draw_section_card(canvas, theme, [x, y, w, gp_card_h]);
        let mut gy = y + card_pad;
        let pad_tag = if has_pads {
            format!("{} Connected", state.live_gamepads.len())
        } else {
            "Standby".to_owned()
        };
        ui_kit::section_kicker(
            canvas,
            [cx, gy, cw, kicker_h],
            "GAMEPADS & LIVE INPUT",
            Some((&pad_tag, theme.emerald())),
            safe_ink(theme.palette.text_secondary, card_bg, &theme.palette),
        );
        gy += kicker_h + 6.0;

        let gp_items = [
            ActionItem {
                id: "gamepad:touch_toggle".to_owned(),
                label: if state.touch_gamepad_open {
                    "Touch Pad: ON".to_owned()
                } else {
                    "Touch Pad".to_owned()
                },
                role: ElementRole::Toggle,
                active: state.touch_gamepad_open,
                danger: false,
                emerald: true,
                icon: Some(icons::ui::GAMEPAD),
            },
            ActionItem {
                id: "gamepad:rumble_toggle".to_owned(),
                label: if state.gamepad_rumble {
                    "Rumble: ON".to_owned()
                } else {
                    "Rumble: OFF".to_owned()
                },
                role: ElementRole::Toggle,
                active: state.gamepad_rumble,
                danger: false,
                emerald: true,
                icon: Some(icons::ui::ACTIVITY),
            },
        ];
        draw_action_row(canvas, ctx, card_bg, [cx, gy, cw, chip_h], &gp_items, 10.0);
        gy += chip_h + 6.0;

        let viz_rect = [cx, gy, cw, viz_h];
        let rec_bg = theme.recess_fill.blend_over(card_bg);
        canvas.rounded_rect(viz_rect, 8.0, theme.recess_fill);
        canvas.outline(viz_rect, 8.0, 1.0, theme.card_border);
        if let Some(pad) = state.live_gamepads.first() {
            let pad_title = if pad.name.is_empty() {
                format!("Controller {}", pad.index + 1)
            } else {
                pad.name.clone()
            };
            draw_fitted_face(
                canvas,
                [cx + 8.0, gy + 3.0, cw - 16.0, 13.0],
                9.5,
                Face::MonoBold,
                safe_ink(theme.emerald(), rec_bg, &theme.palette),
                TextAlign::Left,
                &pad_title,
            );
            ui_kit::live_gamepad_visualizer(
                canvas,
                [cx + 10.0, gy + 17.0, cw - 20.0, (viz_h - 21.0).max(28.0)],
                pad,
                &theme.palette,
            );
            canvas.tag_element(
                "selkies_live_gamepad",
                ElementRole::Chart,
                &pad_title,
                viz_rect,
                false,
                false,
                Some(theme.palette.text_primary),
                Some(rec_bg),
            );
        } else {
            canvas.icon(
                [cx + 10.0, gy + (viz_h - 16.0) * 0.5, 16.0, 16.0],
                15.0,
                icons::ui::GAMEPAD,
                safe_ink(theme.palette.text_muted, rec_bg, &theme.palette),
            );
            draw_fitted_face(
                canvas,
                [cx + 32.0, gy + 4.0, (cw - 42.0).max(20.0), viz_h - 8.0],
                10.5,
                Face::Regular,
                safe_ink(theme.palette.text_secondary, rec_bg, &theme.palette),
                TextAlign::Left,
                "Press any button on a connected controller",
            );
        }
        y += gp_card_h + card_gap;
    }

    // 3. Sharing Links Card.
    if ctx.flags.sharing {
        let mut share_items = Vec::with_capacity(4);
        if ctx.flags.enable_shared {
            share_items.push(ActionItem {
                id: "share:copy:shared".to_owned(),
                label: "Shared".to_owned(),
                role: ElementRole::Button,
                active: false,
                danger: false,
                emerald: false,
                icon: Some(icons::ui::SHARE),
            });
        }
        if ctx.flags.enable_player2 {
            share_items.push(ActionItem {
                id: "share:copy:player2".to_owned(),
                label: "Player 2".to_owned(),
                role: ElementRole::Button,
                active: false,
                danger: false,
                emerald: false,
                icon: None,
            });
        }
        if ctx.flags.enable_player3 {
            share_items.push(ActionItem {
                id: "share:copy:player3".to_owned(),
                label: "Player 3".to_owned(),
                role: ElementRole::Button,
                active: false,
                danger: false,
                emerald: false,
                icon: None,
            });
        }
        if ctx.flags.enable_player4 {
            share_items.push(ActionItem {
                id: "share:copy:player4".to_owned(),
                label: "Player 4".to_owned(),
                role: ElementRole::Button,
                active: false,
                danger: false,
                emerald: false,
                icon: None,
            });
        }
        if !share_items.is_empty() {
            let sh_desired = if cw >= 340.0 { share_items.len() } else { 2 };
            let sh_cols = fit_cols(cw, sh_desired, GAP, min_item_w);
            let sh_rows = share_items.len().div_ceil(sh_cols);
            let sh_grid_h = (sh_rows as f32) * chip_h + ((sh_rows.saturating_sub(1)) as f32) * GAP;
            let sh_card_h = card_pad * 2.0 + kicker_h + 6.0 + sh_grid_h;
            draw_section_card(canvas, theme, [x, y, w, sh_card_h]);
            ui_kit::section_kicker(
                canvas,
                [cx, y + card_pad, cw, kicker_h],
                "SHARING LINKS",
                Some(("Copy Invite", theme.palette.text_muted)),
                safe_ink(theme.palette.text_secondary, card_bg, &theme.palette),
            );
            draw_action_grid(
                canvas,
                ctx,
                card_bg,
                [cx, y + card_pad + kicker_h + 6.0, cw, sh_grid_h],
                &share_items,
                sh_cols,
                chip_h,
                10.0,
            );
            y += sh_card_h + card_gap;
        }
    }

    // 4. Viewer Grants P1-P4 Card.
    let grant_count = state.viewer_grants.len().min(4);
    if grant_count > 0 {
        let grants_h =
            (grant_count as f32) * chip_h + ((grant_count.saturating_sub(1)) as f32) * GAP;
        let gr_card_h = card_pad * 2.0 + kicker_h + 6.0 + grants_h;
        draw_section_card(canvas, theme, [x, y, w, gr_card_h]);
        ui_kit::section_kicker(
            canvas,
            [cx, y + card_pad, cw, kicker_h],
            "VIEWER GRANTS",
            Some(("P1-P4", theme.emerald())),
            safe_ink(theme.palette.text_secondary, card_bg, &theme.palette),
        );
        let gy = y + card_pad + kicker_h + 6.0;
        draw_viewer_grants_p1_p4(
            canvas,
            ctx,
            card_bg,
            [cx, gy, cw, chip_h],
            gy + grants_h + 1.0,
            font_size,
        );
        y += gr_card_h + card_gap;
    }

    (y - card_gap).max(start_y)
}

/// Renders Tab 4 (`Stats` / `Telemetry`) unconditionally inside the scrollable mobile sheet,
/// showing Diagnostics, FPS sparkline, Host GPU/CPU/MEM bars, Stream Pipeline readout, Latency
/// Waterfall, and ALL 12 WebSockets / 16 WebRTC telemetry tiles.
fn draw_mobile_telemetry_tab(
    canvas: &mut Canvas,
    ctx: &PulseCtx<'_>,
    parent_bg: Color,
    x: f32,
    start_y: f32,
    w: f32,
) -> f32 {
    let state = ctx.state;
    let theme = &ctx.theme;
    let card_bg = theme.card_opaque();
    let tile_bg = theme.btn_fill.blend_over(parent_bg);
    let mut y = start_y;
    let gap = 8.0_f32;
    let (gpu, cpu, mem) = live_resource_pcts(state);

    // 1. Export Session Diagnostics button.
    let diag_h = ctx.btn_h();
    draw_pill_button(
        canvas,
        ctx,
        parent_bg,
        [x, y, w, diag_h],
        "modal:diagnostics",
        "Export Session Diagnostics",
        PillStyle {
            role: ElementRole::Button,
            focused: ctx.focused_id == Some("modal:diagnostics"),
            active: false,
            danger: false,
            emerald: false,
            icon: Some(icons::ui::TERMINAL),
            font_size: 11.0,
        },
    );
    y += diag_h + gap;

    // 2. Live FPS area_sparkline + host resource utilization bars.
    if w >= 340.0 {
        let top_h = 80.0;
        let spark_w = ((w - gap) * 0.56).floor();
        let res_w = (w - gap - spark_w).max(0.0);
        draw_spark_box(canvas, state, theme, card_bg, [x, y, spark_w, top_h]);

        let res_rect = [x + spark_w + gap, y, res_w, top_h];
        draw_section_card(canvas, theme, res_rect);
        draw_resource_bars(
            canvas,
            theme,
            card_bg,
            [
                res_rect[0] + 8.0,
                res_rect[1] + 8.0,
                res_rect[2] - 16.0,
                res_rect[3] - 16.0,
            ],
            gpu,
            cpu,
            mem,
        );
        canvas.tag_element(
            "selkies_resource_bars",
            ElementRole::Chart,
            "Host Resource Utilization",
            res_rect,
            false,
            false,
            Some(theme.palette.text_primary),
            Some(card_bg),
        );
        y += top_h + gap;
    } else {
        let spark_h = 74.0;
        draw_spark_box(canvas, state, theme, card_bg, [x, y, w, spark_h]);
        y += spark_h + gap;

        let res_h = 66.0;
        let res_rect = [x, y, w, res_h];
        draw_section_card(canvas, theme, res_rect);
        draw_resource_bars(
            canvas,
            theme,
            card_bg,
            [
                res_rect[0] + 8.0,
                res_rect[1] + 8.0,
                res_rect[2] - 16.0,
                res_rect[3] - 16.0,
            ],
            gpu,
            cpu,
            mem,
        );
        canvas.tag_element(
            "selkies_resource_bars",
            ElementRole::Chart,
            "Host Resource Utilization",
            res_rect,
            false,
            false,
            Some(theme.palette.text_primary),
            Some(card_bg),
        );
        y += res_h + gap;
    }

    // 3. Live Stream Pipeline readout card.
    let pipe_h = 56.0;
    draw_section_card(canvas, theme, [x, y, w, pipe_h]);
    let si = &state.stream_info;
    let backend = if si.backend.is_empty() {
        "wayland/x11"
    } else {
        si.backend.as_str()
    };
    let capture = if si.capture.is_empty() {
        "capture"
    } else {
        si.capture.as_str()
    };
    let enc_resolved = state.settings.resolve("encoder", &ctx.cond);
    let enc = if si.encoder_name.is_empty() {
        enc_resolved.value.as_str().unwrap_or("h264enc")
    } else {
        si.encoder_name.as_str()
    };
    let dec = if si.decoder_name.is_empty() {
        "client decode"
    } else {
        si.decoder_name.as_str()
    };
    let zc_tag = if si.zero_copy {
        "ZERO-COPY"
    } else if si.hardware_encode {
        "HW ENCODE"
    } else {
        transport_label(state.snapshot.transport)
    };
    ui_kit::section_kicker(
        canvas,
        [x + 8.0, y + 6.0, w - 16.0, 13.0],
        "LIVE STREAM PIPELINE",
        Some((zc_tag, theme.emerald())),
        safe_ink(theme.palette.text_secondary, card_bg, &theme.palette),
    );
    let line1 = format!(
        "{backend} ({capture}) -> {enc}{} -> {dec}{}",
        if si.hardware_encode { " [HW]" } else { "" },
        if si.hardware_decode { " [HW]" } else { "" }
    );
    draw_fitted_face(
        canvas,
        [x + 8.0, y + 22.0, w - 16.0, 14.0],
        10.0,
        Face::MonoBold,
        safe_ink(theme.palette.text_primary, card_bg, &theme.palette),
        TextAlign::Left,
        &line1,
    );
    let res_str = if !si.resolution_label.is_empty() {
        si.resolution_label.clone()
    } else {
        format!(
            "{}x{} @ {:.0} Hz",
            state.snapshot.telemetry.width.max(1280),
            state.snapshot.telemetry.height.max(720),
            live_fps(state)
        )
    };
    let line2 = if si.gpu_name.is_empty() {
        res_str
    } else {
        format!("{} · {res_str}", si.gpu_name)
    };
    draw_fitted_face(
        canvas,
        [x + 8.0, y + 38.0, w - 16.0, 13.0],
        9.5,
        Face::Mono,
        safe_ink(theme.palette.text_muted, card_bg, &theme.palette),
        TextAlign::Left,
        &line2,
    );
    y += pipe_h + gap;

    // 4. Pipeline latency waterfall card.
    let wf_h = 36.0;
    draw_section_card(canvas, theme, [x, y, w, wf_h]);
    let stages = state.telemetry.pipeline_waterfall();
    let total_ms: f32 = stages.iter().map(|s| s.duration_ms).sum();
    let tag = format!("{total_ms:.1} ms total");
    ui_kit::section_kicker(
        canvas,
        [x + 8.0, y + 5.0, w - 16.0, 12.0],
        "PIPELINE WATERFALL",
        Some((&tag, theme.cyan())),
        safe_ink(theme.palette.text_secondary, card_bg, &theme.palette),
    );
    ui_kit::stacked_waterfall_bar(
        canvas,
        [x + 8.0, y + 20.0, w - 16.0, 9.0],
        &[
            (stages[0].duration_ms, theme.cyan()),
            (stages[1].duration_ms, theme.magenta()),
            (stages[2].duration_ms, theme.violet),
            (stages[3].duration_ms, theme.palette.warning),
            (stages[4].duration_ms, theme.emerald()),
        ],
        4.5,
    );
    y += wf_h + gap;

    // 5. ALL 12 WebSockets / 16 WebRTC telemetry tiles cleanly gridded.
    let tiles = state
        .telemetry
        .tiles_for_transport(state.snapshot.transport);
    let cols: usize = if w >= 380.0 {
        4
    } else if w >= 240.0 {
        3
    } else {
        2
    };
    let tile_gap = 6.0_f32;
    let tile_w = ((w - tile_gap * ((cols - 1) as f32)) / (cols as f32))
        .floor()
        .max(1.0);
    let tile_h = 40.0_f32;
    let rows = tiles.len().div_ceil(cols).max(1);
    for (idx, tile) in tiles.iter().enumerate() {
        let col = idx % cols;
        let row = idx / cols;
        let tx = x + (col as f32) * (tile_w + tile_gap);
        let ty = y + (row as f32) * (tile_h + tile_gap);
        let tw = if col + 1 == cols {
            (x + w - tx).max(tile_w)
        } else {
            tile_w
        };
        draw_telemetry_tile(canvas, theme, tile_bg, [tx, ty, tw, tile_h], tile);
    }
    y += (rows as f32) * tile_h + ((rows.saturating_sub(1)) as f32) * tile_gap;

    y
}

/// Renders the full-width top floating status bar with Selkies emblem, `state.app_title()`,
/// 3-state Input Ownership track, Display badge, Search button, and Close button.
fn draw_top_status_bar(canvas: &mut Canvas, ctx: &PulseCtx<'_>, rect: [f32; 4]) {
    let state = ctx.state;
    let theme = &ctx.theme;
    canvas.begin_region(RegionKind::Chrome, "Selkies Top Status Bar", rect);
    let bg_opaque = theme.panel_opaque();

    if ctx.is_gpu {
        canvas.radial_glow(
            [rect[0] + 54.0, rect[1] + rect[3] * 0.5],
            76.0,
            theme.magenta().with_alpha(38),
        );
    }
    ui_kit::glass_panel(
        canvas,
        rect,
        12.0,
        theme.panel_top,
        theme.panel_bot,
        theme.card_border,
        theme.specular_alpha,
        if ctx.is_gpu {
            theme.shadow
        } else {
            Color::TRANSPARENT
        },
    );

    let btn_h = if ctx.metrics.touch {
        TOUCH_MIN_PX.min((rect[3] - 4.0).max(16.0))
    } else {
        30.0_f32.min((rect[3] - 10.0).max(16.0))
    };
    let btn_y = rect[1] + (rect[3] - btn_h) * 0.5;
    let pad_x = 10.0;

    // Right interactive controls: Quick Command Palette (`modal:palette`) and `close_dashboard`.
    let close_w = (if ctx.metrics.touch {
        84.0_f32
    } else if rect[2] >= 960.0 {
        108.0_f32
    } else {
        76.0_f32
    })
    .min((rect[2] - pad_x * 2.0).max(24.0));
    let search_w = if ctx.metrics.touch { 82.0 } else { 86.0 };
    let hub_w = 76.0_f32;

    let close_x = (rect[0] + rect[2] - pad_x - close_w).max(rect[0] + pad_x);
    let show_search = close_x - GAP - search_w >= rect[0] + pad_x + 48.0;
    let search_x = close_x - GAP - search_w;
    let hub_anchor = if show_search { search_x } else { close_x };
    let hub_x = hub_anchor - GAP - hub_w;
    let show_hub =
        state.snapshot.capabilities.supports_sealskin_hub && hub_x >= rect[0] + pad_x + 48.0;

    if show_hub {
        draw_pill_button(
            canvas,
            ctx,
            bg_opaque,
            [hub_x, btn_y, hub_w, btn_h],
            "session:return_hub",
            "Hub",
            PillStyle {
                role: ElementRole::Button,
                focused: ctx.focused_id == Some("session:return_hub"),
                active: false,
                danger: false,
                emerald: false,
                icon: Some(icons::ui::LAYERS),
                font_size: 10.5,
            },
        );
    }

    if show_search {
        draw_pill_button(
            canvas,
            ctx,
            bg_opaque,
            [search_x, btn_y, search_w, btn_h],
            "modal:palette",
            "Search",
            PillStyle {
                role: ElementRole::Button,
                focused: ctx.focused_id == Some("modal:palette"),
                active: false,
                danger: false,
                emerald: false,
                icon: Some(icons::ui::SEARCH),
                font_size: 10.5,
            },
        );
    }

    let close_label = if close_w >= 104.0 {
        "Guide / Close"
    } else {
        "Close"
    };
    draw_pill_button(
        canvas,
        ctx,
        bg_opaque,
        [close_x, btn_y, close_w, btn_h],
        "close_dashboard",
        close_label,
        PillStyle {
            role: ElementRole::Button,
            focused: ctx.focused_id == Some("close_dashboard"),
            active: false,
            danger: false,
            emerald: false,
            icon: if close_w >= 104.0 {
                None
            } else {
                Some(icons::ui::CLOSE)
            },
            font_size: 10.5,
        },
    );

    // Active display badge pill right of center.
    let anchor_left = if show_hub {
        hub_x
    } else if show_search {
        search_x
    } else {
        close_x
    };
    let mut left_limit = anchor_left - 10.0;
    if rect[2] >= 780.0 && show_search {
        let disp_lbl = if ctx.flags.is_secondary_display {
            "Display 2"
        } else {
            "Display 1"
        };
        let disp_w = 78.0;
        let disp_h = 24.0;
        let disp_x = anchor_left - 10.0 - disp_w;
        let disp_y = rect[1] + (rect[3] - disp_h) * 0.5;
        let disp_rect = [disp_x, disp_y, disp_w, disp_h];
        if ctx.is_gpu {
            canvas.focus_glow(disp_rect, 8.0, 5.0, theme.magenta().with_alpha(90));
        }
        canvas.grad_h(disp_rect, 8.0, theme.magenta(), theme.violet);
        let disp_bg = theme.magenta().lerp(theme.violet, 0.5);
        let disp_ink = safe_ink(Color::WHITE, disp_bg, &theme.palette);
        draw_fitted_face(
            canvas,
            [disp_x + 4.0, disp_y + 2.0, disp_w - 8.0, disp_h - 4.0],
            10.5,
            Face::Bold,
            disp_ink,
            TextAlign::Center,
            disp_lbl,
        );
        left_limit = disp_x - 10.0;
    }

    // Left Selkies brand mark + `state.app_title()`.
    let emblem_sz = 26.0;
    let emblem_x = rect[0] + pad_x;
    let emblem_y = rect[1] + (rect[3] - emblem_sz) * 0.5;
    ui_kit::draw_selkies_mark(
        canvas,
        [emblem_x, emblem_y, emblem_sz, emblem_sz],
        theme.magenta(),
        theme.violet,
        Color::WHITE,
    );

    let title = state.app_title();
    let word_x = emblem_x + emblem_sz + 8.0;
    let title_measured = canvas.measure_text_face(Face::Bold, 14.0, title).0.ceil();
    let avail_word = (left_limit - word_x).max(0.0);
    let word_w = safe_clamp(
        title_measured,
        60.0_f32.min(avail_word),
        156.0_f32.min(avail_word),
    );
    let brand_ink = safe_ink(theme.pink_hi, bg_opaque, &theme.palette);
    if word_w >= 20.0 {
        draw_fitted_face(
            canvas,
            [word_x, rect[1] + 4.0, word_w, (rect[3] - 8.0).max(0.0)],
            14.0,
            Face::Bold,
            brand_ink,
            TextAlign::Left,
            title,
        );
    }

    // 3-state Input Ownership Pill Track (`STREAMING` | `OSD CAPTURED` | `GAMING LOCK`).
    let track_x = word_x + word_w + 10.0;
    let track_avail = (left_limit - track_x).max(0.0);
    if track_avail >= 160.0 {
        draw_ownership_track(
            canvas,
            ctx,
            bg_opaque,
            [
                track_x,
                rect[1] + (rect[3] - 26.0) * 0.5,
                track_avail.min(392.0),
                26.0,
            ],
        );
    }

    canvas.end_region();
}

/// Renders the 3-state Input Ownership pill track (`STREAMING` | `OSD CAPTURED` | `GAMING LOCK`).
fn draw_ownership_track(canvas: &mut Canvas, ctx: &PulseCtx<'_>, parent_bg: Color, rect: [f32; 4]) {
    let ownership = ctx.state.snapshot.input_ownership;
    let theme = &ctx.theme;
    let radius = rect[3] * 0.5;
    let track_bg = theme.recess_fill.blend_over(parent_bg);
    canvas.rounded_rect(rect, radius, theme.recess_fill);
    canvas.outline(rect, radius, 1.0, theme.card_border);

    let compact = rect[2] < 320.0;
    let steps = [
        (
            if compact { "STREAM" } else { "STREAMING" },
            ownership == InputOwnership::Streaming,
            theme.emerald(),
        ),
        (
            if compact { "OSD FOCUS" } else { "OSD CAPTURED" },
            ownership == InputOwnership::OsdCaptured || ownership == InputOwnership::Hub,
            theme.cyan(),
        ),
        (
            if compact { "LOCK" } else { "GAMING LOCK" },
            ownership == InputOwnership::GamingLock,
            theme.violet_hi,
        ),
    ];

    let inner_pad = 3.0;
    let seg_gap = 4.0;
    let total_w = (rect[2] - inner_pad * 2.0 - seg_gap * 2.0).max(0.0);
    let weights = [0.29_f32, 0.40_f32, 0.31_f32];
    let mut cx = rect[0] + inner_pad;
    let sy = rect[1] + inner_pad;
    let sh = (rect[3] - inner_pad * 2.0).max(12.0);
    let sr = sh * 0.5;

    for (idx, (label, active, col)) in steps.iter().enumerate() {
        let sw = if idx == 2 {
            (rect[0] + rect[2] - inner_pad - cx).max(20.0)
        } else {
            (total_w * weights[idx]).floor()
        };
        let srect = [cx, sy, sw, sh];
        let seg_bg = if *active {
            if ctx.is_gpu {
                canvas.focus_glow(srect, sr, 6.0, col.with_alpha(92));
            }
            let tint = col.with_alpha(44);
            canvas.rounded_rect(srect, sr, tint);
            canvas.outline(srect, sr, 1.0, col.with_alpha(180));
            tint.blend_over(track_bg)
        } else {
            track_bg
        };

        let dot_r = 2.5;
        let dot_x = cx + 8.0;
        let dot_y = sy + sh * 0.5;
        let ink = if *active {
            safe_ink(*col, seg_bg, &theme.palette)
        } else {
            safe_ink(theme.palette.text_muted, seg_bg, &theme.palette)
        };
        canvas.circle([dot_x, dot_y], dot_r, ink);

        draw_fitted_face(
            canvas,
            [cx + 14.0, sy + 1.0, (sw - 18.0).max(0.0), sh - 2.0],
            9.5,
            Face::MonoBold,
            ink,
            TextAlign::Center,
            label,
        );
        cx += sw + seg_gap;
    }

    let active_label = match ownership {
        InputOwnership::Streaming => "STREAMING",
        InputOwnership::OsdCaptured => "OSD CAPTURED",
        InputOwnership::GamingLock => "GAMING LOCK",
        InputOwnership::Hub => "HUB",
    };
    canvas.tag_element(
        "selkies_ownership_banner",
        ElementRole::Label,
        active_label,
        rect,
        false,
        false,
        Some(safe_ink(theme.cyan(), track_bg, &theme.palette)),
        Some(track_bg),
    );
}

/// Computes the tight content height for the Dual-Wing Left Quick Session Rail within `max_h`.
fn left_wing_content_height(ctx: &PulseCtx<'_>, max_h: f32) -> f32 {
    let state = ctx.state;
    let pad = 10.0;
    let limit = (max_h - pad).max(0.0);
    let mut y = 4.0 + 30.0 + 7.0;
    let mut last_end = y;
    let card_gap = if ctx.metrics.touch { 6.0 } else { 7.0 };
    let btn_h = ctx.btn_h();
    let card_pad = 8.0;
    let kicker_h = 14.0;

    // Card 1: Stats Overlay.
    let stats_card_h = card_pad * 2.0 + kicker_h + 5.0 + btn_h;
    if y + stats_card_h <= limit + 0.5 {
        last_end = y + stats_card_h;
        y = last_end + card_gap;
    }

    // Card 2: Display & Capture.
    let cap_items = build_display_capture_items(ctx, ctx.metrics.touch);
    if !cap_items.is_empty() {
        let cap_rows = if cap_items.len() > 3 { 2 } else { 1 };
        let cap_body_h = (cap_rows as f32) * btn_h + if cap_rows == 2 { GAP } else { 0.0 };
        let cap_card_h = card_pad * 2.0 + kicker_h + 5.0 + cap_body_h;
        if y + cap_card_h <= limit + 0.5 {
            last_end = y + cap_card_h;
            y = last_end + card_gap;
        }
    }

    // Card 3: Live Pipelines (`!is_secondary_display`).
    if !ctx.flags.is_secondary_display && has_any_pipeline_toggle(&ctx.flags) {
        let tile_h = if ctx.metrics.touch {
            TOUCH_MIN_PX
        } else {
            48.0
        };
        let pipe_card_h = card_pad * 2.0 + kicker_h + 5.0 + tile_h;
        if y + pipe_card_h <= limit + 0.5 {
            last_end = y + pipe_card_h;
            y = last_end + card_gap;
        }
    }

    // Primary Workspace Cards (`Apps` & `Files`) right under `LIVE PIPELINES`.
    let has_primary_ws = has_primary_workspace_cards(ctx.flags);
    let mut drew_primary_ws = false;
    if has_primary_ws {
        let ws_h = if ctx.metrics.touch { 54.0 } else { 52.0 };
        if y + ws_h <= limit + 0.5 {
            last_end = y + ws_h;
            y = last_end + card_gap;
            drew_primary_ws = true;
        }
    }

    // Pre-calculate Quick Tools card height so it stays reachable.
    let tools_items = build_quick_tools_items(ctx, false, !drew_primary_ws);
    let tools_cols: usize = if ctx.metrics.touch || drew_primary_ws {
        3
    } else {
        4
    };
    let tools_rows = tools_items.len().div_ceil(tools_cols).max(1);
    let tools_body_h = (tools_rows as f32) * btn_h + ((tools_rows.saturating_sub(1)) as f32) * GAP;
    let tools_card_h = if tools_items.is_empty() {
        0.0
    } else {
        card_pad * 2.0 + kicker_h + 5.0 + tools_body_h
    };
    let reserve_tools = if tools_items.is_empty() {
        0.0
    } else {
        tools_card_h + card_gap
    };
    let rem_before_tools = (limit - y - reserve_tools).max(0.0);

    // Card 4: Audio & Conditional MPRIS Media.
    let vol_h = if ctx.metrics.touch {
        TOUCH_MIN_PX
    } else {
        32.0
    };
    let active_media = if ctx.flags.media {
        state.media_player.as_ref()
    } else {
        None
    };
    let vol_card_h = card_pad * 2.0 + kicker_h + 5.0 + vol_h;
    if let Some(media) = active_media {
        let mpris_btn_h = if ctx.metrics.touch {
            TOUCH_MIN_PX
        } else {
            28.0
        };
        let show_seek = media.can_seek && media.length_secs > 0.0 && !ctx.metrics.touch;
        let media_card_h = card_pad * 2.0
            + kicker_h
            + 5.0
            + vol_h
            + 6.0
            + 18.0
            + 4.0
            + mpris_btn_h
            + if show_seek { 20.0 } else { 0.0 };
        if rem_before_tools >= media_card_h {
            last_end = y + media_card_h;
            y = last_end + card_gap;
        } else if rem_before_tools >= vol_card_h {
            last_end = y + vol_card_h;
            y = last_end + card_gap;
        }
    } else if rem_before_tools >= vol_card_h {
        last_end = y + vol_card_h;
        y = last_end + card_gap;
    }

    // Card 5: Quick Tools.
    if !tools_items.is_empty() && y + tools_card_h <= limit + 0.5 {
        last_end = y + tools_card_h;
        y = last_end + card_gap;
    }

    // Card 6: Display Topology (compact fixed height).
    let topo_h = 74.0;
    if y + topo_h <= limit + 0.5 {
        last_end = y + topo_h;
    }

    (last_end + pad).min(max_h)
}

/// Computes the tight content height for the Right Configuration & Tools Blade within `max_h`.
fn right_wing_content_height(
    ctx: &PulseCtx<'_>,
    width: f32,
    max_h: f32,
    compact: bool,
    show_header: bool,
    volume_in_left_rail: bool,
) -> f32 {
    let pad = if compact { 8.0 } else { 10.0 };
    let w = (width - pad * 2.0).max(0.0);
    let mut chrome_top = 5.0;
    if show_header {
        let hdr_h = if compact { 24.0 } else { 28.0 };
        chrome_top += hdr_h + 6.0;
    }
    let tab_h = if ctx.metrics.touch {
        TOUCH_MIN_PX
    } else {
        30.0
    };
    chrome_top += tab_h + 10.0;
    let avail_body = (max_h - chrome_top - pad).max(0.0);
    if avail_body <= 0.0 || w < 64.0 {
        return (chrome_top + pad).min(max_h);
    }

    let active_tab = ctx.state.active_tab % TAB_TITLES.len();
    let body_h = match active_tab {
        0 => video_tab_content_height(ctx, w, avail_body, compact),
        1 => display_tab_content_height(ctx, w, avail_body, compact),
        2 => audio_tab_content_height(ctx, avail_body, volume_in_left_rail),
        3 => tools_tab_content_height(ctx, avail_body, compact),
        _ => telemetry_tab_content_height(ctx, w, avail_body),
    };

    (chrome_top + body_h.min(avail_body) + pad).min(max_h)
}

/// Computes the exact content height of Tab 0 (`Video`) within `avail_h`.
fn video_tab_content_height(ctx: &PulseCtx<'_>, w: f32, avail_h: f32, compact: bool) -> f32 {
    let state = ctx.state;
    let row_h = ctx.btn_h();
    let chip_h = if ctx.metrics.touch {
        TOUCH_MIN_PX
    } else {
        26.0
    };
    let slider_h = if ctx.metrics.touch {
        TOUCH_MIN_PX
    } else {
        36.0
    };
    let inner_gap = if ctx.metrics.touch { 5.0 } else { 4.0 };
    let card_pad = if compact { 6.0 } else { 8.0 };
    let header_h = if compact || ctx.metrics.touch {
        0.0
    } else {
        15.0
    };

    let mut y = 0.0_f32;
    let mut last_end = 0.0_f32;

    if !state.presets.presets.is_empty() {
        let show_card = !compact && !ctx.metrics.touch && avail_h >= 240.0;
        let block_h = if show_card {
            12.0 + 13.0 + 4.0 + chip_h
        } else {
            row_h
        };
        if y + block_h <= avail_h + 0.5 {
            last_end = y + block_h;
            y = last_end + 6.0;
        }
    }

    let active_encoder = state
        .settings
        .resolve("encoder", &ctx.cond)
        .value
        .as_str()
        .unwrap_or("h264enc")
        .to_owned();
    let is_jpeg = active_encoder.eq_ignore_ascii_case("jpeg");
    let show_transport = ctx.flags.enable_dual_mode;
    let show_encoder = state.is_setting_visible("encoder");
    let show_rate_control = ctx.flags.enable_rate_control
        && !is_jpeg
        && state.is_setting_visible("rate_control_mode")
        && !state.allowed_rate_controls().is_empty();
    let encoders = state.allowed_encoders();
    let enc_cols: usize = if (ctx.metrics.touch && w < 380.0) || w < 360.0 {
        3
    } else {
        encoders.len().clamp(1, 6)
    };
    let enc_rows = if show_encoder && !encoders.is_empty() {
        encoders.len().div_ceil(enc_cols)
    } else {
        0
    };
    let show_bitrate = state.is_setting_visible("video_bitrate") && !is_jpeg;
    let show_fps = state.is_setting_visible("framerate");
    let show_crf = state.is_setting_visible("video_crf") && !is_jpeg;
    let show_jpeg_q = is_jpeg
        && state.snapshot.transport == TransportKind::WebSockets
        && state.is_setting_visible("jpeg_quality");

    let mut rows_a: Vec<f32> = Vec::with_capacity(8);
    if show_transport {
        rows_a.push(chip_h);
    }
    if show_encoder {
        rows_a.push(row_h);
        if enc_rows > 0 {
            rows_a.push((enc_rows as f32) * chip_h + ((enc_rows.saturating_sub(1)) as f32) * GAP);
        }
    }
    if show_rate_control {
        rows_a.push(chip_h);
    }
    if show_bitrate {
        rows_a.push(slider_h);
    }
    if show_fps {
        rows_a.push(slider_h);
    }
    if show_crf {
        rows_a.push(slider_h);
    }
    if show_jpeg_q {
        rows_a.push(slider_h);
    }

    if !rows_a.is_empty() && avail_h - y >= row_h {
        let mut inner_a = if header_h > 0.0 { header_h + 5.0 } else { 0.0 };
        for (idx, h) in rows_a.iter().copied().enumerate() {
            if idx > 0 {
                inner_a += inner_gap;
            }
            inner_a += h;
        }
        let planned_a = if compact {
            inner_a
        } else {
            card_pad * 2.0 + inner_a
        };
        let card_a_h = planned_a.min((avail_h - y).max(0.0));
        last_end = y + card_a_h;
        y = last_end + if compact { inner_gap } else { 6.0 };
    }

    let visible_toggles = visible_video_toggles(state);
    let rem_b = (avail_h - y).max(0.0);
    let tog_h = if ctx.metrics.touch {
        TOUCH_MIN_PX
    } else {
        29.0
    };
    if !visible_toggles.is_empty() && rem_b >= tog_h {
        let use_card_b = !compact && rem_b >= card_pad * 2.0 + 18.0 + tog_h;
        let bw = if use_card_b {
            (w - card_pad * 2.0).max(0.0)
        } else {
            w
        };
        let cols: usize = if !compact && !ctx.metrics.touch && bw >= 380.0 {
            2
        } else {
            1
        };
        let rows = visible_toggles.len().div_ceil(cols);
        let grid_h = (rows as f32) * tog_h + ((rows.saturating_sub(1)) as f32) * inner_gap;
        let planned_b = if use_card_b {
            card_pad * 2.0 + 18.0 + grid_h
        } else {
            grid_h
        };
        last_end = y + planned_b.min(rem_b);
    }

    last_end.min(avail_h)
}

/// Returns the list of conditional video toggle controls currently visible for `state`.
fn visible_video_toggles(state: &UiState) -> Vec<(&'static str, &'static str, &'static str)> {
    const TOGGLES: [(&str, &str, &str); 6] = [
        (
            "control:video.chroma_444",
            "video_fullcolor",
            "FullColor 4:4:4",
        ),
        ("control:video.ten_bit", "video_10bit", "10-bit Color"),
        (
            "control:video.streaming_mode",
            "video_streaming_mode",
            "Turbo",
        ),
        (
            "control:video.paint_over",
            "use_paint_over_quality",
            "Use Paint-Overs",
        ),
        (
            "control:video.lossless_still",
            "video_lossless_still",
            "Lossless Still",
        ),
        ("control:video.use_cpu", "use_cpu", "Use CPU"),
    ];
    TOGGLES
        .into_iter()
        .filter(|&(_, key, _)| state.is_setting_visible(key))
        .collect()
}

/// Computes the exact content height of Tab 1 (`Display`) within `avail_h`.
fn display_tab_content_height(ctx: &PulseCtx<'_>, w: f32, avail_h: f32, compact: bool) -> f32 {
    let state = ctx.state;
    let row_h = ctx.btn_h();
    let gap = 5.0;
    let use_card = !compact && avail_h >= 160.0;
    let pad = if use_card { 9.0 } else { 0.0 };
    let inner_w = (w - pad * 2.0).max(0.0);
    let mut inner = if use_card { 20.0 } else { 0.0 };
    let mut count = 0_usize;

    let mut push_row = |h: f32| {
        if count > 0 {
            inner += gap;
        }
        inner += h;
        count += 1;
    };

    if !ctx.flags.is_secondary_display && ctx.flags.second_screen {
        push_row(if ctx.metrics.touch {
            TOUCH_MIN_PX
        } else {
            34.0
        });
    }
    if state.is_setting_visible("scaling_dpi") {
        push_row(row_h);
    }
    if state.is_setting_visible("manual_resolution") {
        push_row(row_h);
    }
    if state.show_grab_shortcut_selector() {
        let chip_h = if ctx.metrics.touch {
            TOUCH_MIN_PX
        } else {
            26.0
        };
        let cols: usize = if inner_w >= 390.0 {
            4
        } else if inner_w >= 180.0 {
            2
        } else {
            1
        };
        let rows = GRAB_SHORTCUT_PRESETS.len().div_ceil(cols);
        let grid_h = (rows as f32) * chip_h + (rows.saturating_sub(1) as f32) * gap;
        push_row(18.0 + grid_h);
    }

    let is_mobile = state.snapshot.capabilities.is_mobile;
    let display_keys: [(&str, bool); 8] = [
        ("use_css_scaling", true),
        ("scaleLocallyManual", true),
        ("anti_aliasing", true),
        ("force_aligned_resolution", true),
        ("hide_on_blur", !is_mobile),
        ("raw_pointer_motion", !is_mobile),
        ("use_browser_cursors", true),
        ("trackpad_mode", ctx.flags.trackpad),
    ];
    for (key, cap_ok) in display_keys {
        if cap_ok && state.is_setting_visible(key) {
            push_row(row_h);
        }
    }

    (pad * 2.0 + inner).min(avail_h)
}

/// Computes the exact content height of Tab 2 (`Audio`) within `avail_h`.
fn audio_tab_content_height(ctx: &PulseCtx<'_>, avail_h: f32, volume_in_left_rail: bool) -> f32 {
    let state = ctx.state;
    let row_h = ctx.btn_h();
    let slider_h = if ctx.metrics.touch {
        TOUCH_MIN_PX
    } else {
        40.0
    };
    let gap = 6.0;
    let use_card = avail_h >= 150.0;
    let pad = if use_card { 9.0 } else { 0.0 };
    let mut inner = if use_card { 20.0 } else { 0.0 };
    let mut count = 0_usize;

    let mut push_row = |h: f32| {
        if count > 0 {
            inner += gap;
        }
        inner += h;
        count += 1;
    };

    if state.is_setting_visible("audio_bitrate") {
        push_row(slider_h);
    }
    if !volume_in_left_rail {
        push_row(slider_h);
    }
    push_row(row_h); // Audio Output.
    push_row(row_h); // Audio Input.
    push_row(row_h); // Mute.
    if ctx.flags.webcam_toggle && state.is_setting_visible("webcam_encoder") {
        push_row(row_h);
    }

    (pad * 2.0 + inner).min(avail_h)
}

/// Computes the exact content height of Tab 3 (`Tools`) within `avail_h`.
fn tools_tab_content_height(ctx: &PulseCtx<'_>, avail_h: f32, compact: bool) -> f32 {
    let state = ctx.state;
    let row_h = ctx.btn_h();
    let chip_h = if ctx.metrics.touch {
        TOUCH_MIN_PX
    } else {
        28.0
    };
    let gap = 6.0;
    let card_pad = 8.0;
    let mut y = 0.0_f32;
    let mut last_end = 0.0_f32;

    // 1. Appearance card.
    let can_switch = state.shell_policy.can_switch();
    let app_rows_h =
        chip_h + 5.0 + row_h + 5.0 + row_h + if can_switch { 5.0 + chip_h } else { 0.0 };
    let app_card_h = if compact {
        app_rows_h
    } else {
        card_pad * 2.0 + 15.0 + 5.0 + app_rows_h
    };
    if y + chip_h <= avail_h + 0.5 {
        let actual_h = app_card_h.min(avail_h - y);
        last_end = y + actual_h;
        y = last_end + gap;
    }

    // 2. Gamepad card.
    if ctx.flags.gamepads && y + chip_h <= avail_h + 0.5 {
        let has_pads = !state.live_gamepads.is_empty();
        let viz_h = if has_pads { 86.0 } else { 44.0 };
        let full_gp_h = card_pad * 2.0 + 16.0 + 4.0 + chip_h + 6.0 + viz_h;
        let show_viz = !compact && (avail_h - y) + 0.5 >= full_gp_h;
        let gp_card_h = if compact {
            chip_h
        } else if show_viz {
            full_gp_h
        } else {
            card_pad * 2.0 + 16.0 + 4.0 + chip_h
        };
        if y + gp_card_h <= avail_h + 0.5 {
            last_end = y + gp_card_h;
            y = last_end + gap;
        }
    }

    // 3. Sharing links card.
    let has_share = ctx.flags.sharing
        && (ctx.flags.enable_shared
            || ctx.flags.enable_player2
            || ctx.flags.enable_player3
            || ctx.flags.enable_player4);
    if has_share {
        let sh_card_h = if compact {
            chip_h
        } else {
            card_pad * 2.0 + 14.0 + 5.0 + chip_h
        };
        if y + sh_card_h <= avail_h + 0.5 {
            last_end = y + sh_card_h;
            y = last_end + gap;
        }
    }

    // 4. Viewer grants P1-P4 rows.
    if !state.viewer_grants.is_empty() && y + row_h <= avail_h + 0.5 {
        for _ in state.viewer_grants.iter().take(4) {
            if y + chip_h > avail_h + 0.5 {
                break;
            }
            last_end = y + chip_h;
            y = last_end + GAP;
        }
    }

    last_end.min(avail_h)
}

/// Computes the exact content height of Tab 4 (`Telemetry`) within `avail_h`.
fn telemetry_tab_content_height(ctx: &PulseCtx<'_>, w: f32, avail_h: f32) -> f32 {
    if w < 80.0 || avail_h < 48.0 {
        return avail_h;
    }
    let mut y = 0.0_f32;
    let mut last_end = 0.0_f32;
    let diag_h = if ctx.metrics.touch {
        TOUCH_MIN_PX
    } else {
        30.0
    };
    if y + diag_h <= avail_h + 0.5 {
        last_end = y + diag_h;
        y = last_end + 7.0;
    }

    let top_h = if avail_h - y >= 260.0 {
        84.0
    } else {
        safe_clamp((avail_h - y) * 0.42, 48.0, 72.0)
    };
    if y + top_h <= avail_h + 0.5 {
        last_end = y + top_h;
        y = last_end + 7.0;
    }

    let pipe_h = 54.0;
    if y + pipe_h <= avail_h + 0.5 && (avail_h - y) >= 92.0 {
        last_end = y + pipe_h;
        y = last_end + 7.0;
    }

    let wf_h = 34.0;
    if y + wf_h + 44.0 <= avail_h {
        last_end = y + wf_h;
        y = last_end + 7.0;
    }

    let rem_h = (avail_h - y).max(0.0);
    if rem_h >= 32.0 {
        let tiles = ctx
            .state
            .telemetry
            .tiles_for_transport(ctx.state.snapshot.transport);
        let cols: usize = if w >= 420.0 {
            4
        } else if w >= 250.0 {
            3
        } else {
            2
        };
        let rows = tiles.len().div_ceil(cols).max(1);
        let tile_gap = 6.0;
        let tall_grid = (rows as f32) * 40.0 + ((rows.saturating_sub(1)) as f32) * tile_gap;
        let tile_h = if tall_grid <= rem_h + 0.5 { 40.0 } else { 32.0 };
        let max_rows = (((rem_h + tile_gap) / (tile_h + tile_gap)).floor() as usize).min(rows);
        if max_rows > 0 {
            let grid_h =
                (max_rows as f32) * tile_h + ((max_rows.saturating_sub(1)) as f32) * tile_gap;
            last_end = y + grid_h;
        }
    }

    last_end.min(avail_h)
}

/// Renders the Left Quick Session Rail in Dual-Wing Desktop/Tablet mode (`safe_w >= 900`).
fn draw_left_quick_wing(canvas: &mut Canvas, ctx: &PulseCtx<'_>, rect: [f32; 4]) {
    let state = ctx.state;
    let theme = &ctx.theme;
    canvas.begin_region(RegionKind::Chrome, "Quick Session Rail", rect);
    let panel_bg = theme.panel_opaque();

    if ctx.is_gpu {
        canvas.radial_glow(
            [rect[0] + 64.0, rect[1] + 28.0],
            124.0,
            theme.magenta().with_alpha(36),
        );
    }
    ui_kit::glass_panel(
        canvas,
        rect,
        14.0,
        theme.panel_top,
        theme.panel_bot,
        theme.card_border,
        theme.specular_alpha,
        if ctx.is_gpu {
            theme.shadow
        } else {
            Color::TRANSPARENT
        },
    );
    // 2.5px magenta-to-pink top accent bar.
    canvas.grad_h(
        [
            rect[0] + 10.0,
            rect[1] + 1.0,
            (rect[2] - 20.0).max(0.0),
            2.5,
        ],
        1.5,
        theme.magenta(),
        theme.pink_hi,
    );

    let pad = 10.0;
    let x = rect[0] + pad;
    let w = (rect[2] - pad * 2.0).max(0.0);
    let max_y = rect[1] + rect[3] - pad;

    // Wing header: `QUICK SESSION RAIL` + live transport/FPS badge.
    let hdr_h = 30.0;
    let hdr_y = rect[1] + 4.0;
    let badge_txt = format!(
        "{} · {:.0} FPS",
        transport_label(state.snapshot.transport),
        live_fps(state)
    );
    let max_badge_w = (w * 0.52).max(0.0);
    let min_badge_w = 104.0_f32.min(max_badge_w);
    let badge_w = safe_clamp(
        canvas.measure_text_face(Face::MonoBold, 11.0, &badge_txt).0 + 22.0,
        min_badge_w,
        max_badge_w,
    );
    if badge_w >= 48.0 {
        let badge_rect = [x + w - badge_w, hdr_y + 4.0, badge_w, 22.0];
        let badge_bg = theme.magenta().with_alpha(38).blend_over(panel_bg);
        ui_kit::badge_pill(
            canvas,
            badge_rect,
            &badge_txt,
            safe_ink(theme.pink_hi, badge_bg, &theme.palette),
            theme.magenta().with_alpha(38),
            theme.magenta().with_alpha(120),
        );
    }
    draw_fitted_face(
        canvas,
        [x, hdr_y + 3.0, (w - badge_w - 8.0).max(0.0), 24.0],
        11.0,
        Face::MonoBold,
        safe_ink(theme.palette.text_secondary, panel_bg, &theme.palette),
        TextAlign::Left,
        "QUICK SESSION RAIL",
    );
    canvas.hairline_h(
        rect[0] + 1.0,
        hdr_y + hdr_h,
        rect[2] - 2.0,
        theme.card_border,
    );

    let mut y = hdr_y + hdr_h + 7.0;
    let card_gap = if ctx.metrics.touch { 6.0 } else { 7.0 };
    let btn_h = ctx.btn_h();
    let card_pad = 8.0;
    let kicker_h = 14.0;
    let card_bg = theme.card_opaque();

    // Card 1: STATS OVERLAY (direct 3-way selector: `set:stats_overlay:0|1|2`).
    let stats_card_h = card_pad * 2.0 + kicker_h + 5.0 + btn_h;
    if y + stats_card_h <= max_y + 0.5 {
        draw_section_card(canvas, theme, [x, y, w, stats_card_h]);
        let cx = x + card_pad;
        let cw = w - card_pad * 2.0;
        ui_kit::section_kicker(
            canvas,
            [cx, y + card_pad, cw, kicker_h],
            "STATS OVERLAY",
            Some((
                stats_overlay_label(state.stats_overlay.mode),
                theme.palette.text_muted,
            )),
            safe_ink(theme.palette.text_secondary, card_bg, &theme.palette),
        );
        let stats_items = build_stats_overlay_items(state);
        draw_action_row(
            canvas,
            ctx,
            card_bg,
            [cx, y + card_pad + kicker_h + 5.0, cw, btn_h],
            &stats_items,
            10.5,
        );
        y += stats_card_h + card_gap;
    }

    // Card 2: DISPLAY & CAPTURE (windowed, fullscreen, gaming lock, add display, rec, seamless).
    let cap_items = build_display_capture_items(ctx, ctx.metrics.touch);
    if !cap_items.is_empty() {
        let cap_rows = if cap_items.len() > 3 { 2 } else { 1 };
        let cap_body_h = (cap_rows as f32) * btn_h + if cap_rows == 2 { GAP } else { 0.0 };
        let cap_card_h = card_pad * 2.0 + kicker_h + 5.0 + cap_body_h;
        if y + cap_card_h <= max_y + 0.5 {
            draw_section_card(canvas, theme, [x, y, w, cap_card_h]);
            let cx = x + card_pad;
            let cw = w - card_pad * 2.0;
            let cap_tag = if state.recording.active {
                "REC · Active"
            } else if ctx.flags.recording {
                "Capture Ready"
            } else {
                "Display Mode"
            };
            ui_kit::section_kicker(
                canvas,
                [cx, y + card_pad, cw, kicker_h],
                "DISPLAY & CAPTURE",
                Some((cap_tag, theme.palette.text_muted)),
                safe_ink(theme.palette.text_secondary, card_bg, &theme.palette),
            );
            draw_action_grid(
                canvas,
                ctx,
                card_bg,
                [cx, y + card_pad + kicker_h + 5.0, cw, cap_body_h],
                &cap_items,
                3,
                btn_h,
                10.0,
            );
            y += cap_card_h + card_gap;
        }
    }

    // Card 3: LIVE PIPELINES (strictly gated on `r.*_toggle` and `!r.is_secondary_display`).
    if !ctx.flags.is_secondary_display && has_any_pipeline_toggle(&ctx.flags) {
        let tile_h = if ctx.metrics.touch {
            TOUCH_MIN_PX
        } else {
            48.0
        };
        let pipe_card_h = card_pad * 2.0 + kicker_h + 5.0 + tile_h;
        if y + pipe_card_h <= max_y + 0.5 {
            draw_section_card(canvas, theme, [x, y, w, pipe_card_h]);
            let cx = x + card_pad;
            let cw = w - card_pad * 2.0;
            let role_tag = match state.snapshot.role {
                SessionRole::Controller => "Primary Controller",
                SessionRole::Collaborator => "Collaborator",
                SessionRole::Viewer => "Viewer Only",
            };
            ui_kit::section_kicker(
                canvas,
                [cx, y + card_pad, cw, kicker_h],
                "LIVE PIPELINES",
                Some((role_tag, theme.palette.text_muted)),
                safe_ink(theme.palette.text_secondary, card_bg, &theme.palette),
            );
            draw_pipeline_tiles(
                canvas,
                ctx,
                card_bg,
                [cx, y + card_pad + kicker_h + 5.0, cw, tile_h],
            );
            y += pipe_card_h + card_gap;
        }
    }

    // Card 3b: Primary Workspace Launchers (`Apps` & `Files`) right under `LIVE PIPELINES`.
    let mut drew_primary_ws = false;
    if has_primary_workspace_cards(ctx.flags) {
        let ws_h = if ctx.metrics.touch { 54.0 } else { 52.0 };
        if y + ws_h <= max_y + 0.5 {
            draw_workspace_primary_cards(canvas, ctx, panel_bg, [x, y, w, ws_h]);
            y += ws_h + card_gap;
            drew_primary_ws = true;
        }
    }

    // Pre-calculate Quick Tools card height so it is always visible and reachable.
    let tools_items = build_quick_tools_items(ctx, false, !drew_primary_ws);
    let tools_cols: usize = if ctx.metrics.touch || drew_primary_ws {
        3
    } else {
        4
    };
    let tools_rows = tools_items.len().div_ceil(tools_cols).max(1);
    let tools_body_h = (tools_rows as f32) * btn_h + ((tools_rows.saturating_sub(1)) as f32) * GAP;
    let tools_card_h = card_pad * 2.0 + kicker_h + 5.0 + tools_body_h;

    let rem_before_tools = (max_y - y - tools_card_h - card_gap).max(0.0);

    // Card 4: AUDIO & CONDITIONAL MPRIS MEDIA.
    // ONLY render the MPRIS Now-Playing deck when `r.media && state.media_player.is_some()`.
    let vol_h = if ctx.metrics.touch {
        TOUCH_MIN_PX
    } else {
        32.0
    };
    let active_media = if ctx.flags.media {
        state.media_player.as_ref()
    } else {
        None
    };

    if let Some(media) = active_media {
        let mpris_btn_h = if ctx.metrics.touch {
            TOUCH_MIN_PX
        } else {
            28.0
        };
        let show_seek = media.can_seek && media.length_secs > 0.0 && !ctx.metrics.touch;
        let media_card_h = card_pad * 2.0
            + kicker_h
            + 5.0
            + vol_h
            + 6.0
            + 18.0
            + 4.0
            + mpris_btn_h
            + if show_seek { 20.0 } else { 0.0 };
        if rem_before_tools >= media_card_h {
            draw_audio_and_mpris_card(
                canvas,
                ctx,
                [x, y, w, media_card_h],
                vol_h,
                mpris_btn_h,
                media,
                show_seek,
            );
            y += media_card_h + card_gap;
        } else if rem_before_tools >= card_pad * 2.0 + kicker_h + 5.0 + vol_h {
            let vol_card_h = card_pad * 2.0 + kicker_h + 5.0 + vol_h;
            draw_volume_only_card(canvas, ctx, [x, y, w, vol_card_h], vol_h);
            y += vol_card_h + card_gap;
        }
    } else {
        // Nothing playing: render compact Audio Volume card cleanly and leave room for Topology.
        let vol_card_h = card_pad * 2.0 + kicker_h + 5.0 + vol_h;
        if rem_before_tools >= vol_card_h {
            draw_volume_only_card(canvas, ctx, [x, y, w, vol_card_h], vol_h);
            y += vol_card_h + card_gap;
        }
    }

    // Card 5: QUICK TOOLS (strictly gated on `r` and `capabilities`).
    if !tools_items.is_empty() && y + tools_card_h <= max_y + 0.5 {
        draw_section_card(canvas, theme, [x, y, w, tools_card_h]);
        let cx = x + card_pad;
        let cw = w - card_pad * 2.0;
        ui_kit::section_kicker(
            canvas,
            [cx, y + card_pad, cw, kicker_h],
            "QUICK TOOLS",
            Some(("Session", theme.palette.text_muted)),
            safe_ink(theme.palette.text_secondary, card_bg, &theme.palette),
        );
        draw_action_grid(
            canvas,
            ctx,
            card_bg,
            [cx, y + card_pad + kicker_h + 5.0, cw, tools_body_h],
            &tools_items,
            tools_cols,
            btn_h,
            9.5,
        );
        y += tools_card_h + card_gap;
    }

    // Card 6: DISPLAY TOPOLOGY / MULTI-MONITOR card at compact fitted height.
    let topo_h = 74.0;
    if y + topo_h <= max_y + 0.5 {
        draw_display_topology_card(canvas, ctx, [x, y, w, topo_h]);
    }

    canvas.end_region();
}

/// Renders the Right Configuration & Tools Blade with ultraviolet-to-cyan top accent bar,
/// animated `PromptFont` `LB`/`RB` bumper tab bar, and all five Selkies-wired tabs.
fn draw_right_config_wing(
    canvas: &mut Canvas,
    ctx: &PulseCtx<'_>,
    rect: [f32; 4],
    compact: bool,
    show_header: bool,
    volume_in_left_rail: bool,
) {
    let state = ctx.state;
    let theme = &ctx.theme;
    canvas.begin_region(RegionKind::Content, "Configuration Blade", rect);
    let panel_bg = theme.panel_opaque();

    if ctx.is_gpu {
        canvas.radial_glow(
            [rect[0] + rect[2] - 72.0, rect[1] + 28.0],
            132.0,
            theme.violet.with_alpha(36),
        );
    }
    ui_kit::glass_panel(
        canvas,
        rect,
        14.0,
        theme.panel_top,
        theme.panel_bot,
        theme.card_border,
        theme.specular_alpha,
        if ctx.is_gpu {
            theme.shadow
        } else {
            Color::TRANSPARENT
        },
    );
    // 2.5px ultraviolet-to-cyan top accent bar.
    canvas.grad_h(
        [
            rect[0] + 10.0,
            rect[1] + 1.0,
            (rect[2] - 20.0).max(0.0),
            2.5,
        ],
        1.5,
        theme.violet,
        theme.cyan(),
    );

    let pad = if compact { 8.0 } else { 10.0 };
    let x = rect[0] + pad;
    let w = (rect[2] - pad * 2.0).max(0.0);
    let max_y = rect[1] + rect[3] - pad;

    let mut y = rect[1] + 5.0;
    if show_header {
        let hdr_h = if compact { 24.0 } else { 28.0 };
        let disp_w = 78.0;
        let disp_bg = theme.violet.with_alpha(44).blend_over(panel_bg);
        ui_kit::badge_pill(
            canvas,
            [x + w - disp_w, y + (hdr_h - 20.0) * 0.5, disp_w, 20.0],
            if ctx.flags.is_secondary_display {
                "DISPLAY 2"
            } else {
                "DISPLAY 1"
            },
            safe_ink(theme.violet_hi, disp_bg, &theme.palette),
            theme.violet.with_alpha(44),
            theme.violet.with_alpha(130),
        );
        draw_fitted_face(
            canvas,
            [x, y + 2.0, (w - disp_w - 8.0).max(0.0), hdr_h - 4.0],
            if compact { 10.5 } else { 11.0 },
            Face::MonoBold,
            safe_ink(theme.palette.text_secondary, panel_bg, &theme.palette),
            TextAlign::Left,
            "CONFIGURATION & TOOLS",
        );
        canvas.hairline_h(rect[0] + 1.0, y + hdr_h, rect[2] - 2.0, theme.card_border);
        y += hdr_h + 6.0;
    }

    let tab_h = if ctx.metrics.touch {
        TOUCH_MIN_PX
    } else {
        30.0
    };
    if y + tab_h > max_y + 0.5 || w < 64.0 {
        canvas.end_region();
        return;
    }

    // Bumper Tab Bar flanked by PromptFont `LB` and `RB` badges with sliding active pill.
    let active_tab = state.active_tab % TAB_TITLES.len();
    draw_bumper_tab_bar(canvas, ctx, panel_bg, [x, y, w, tab_h], active_tab);
    y += tab_h + 6.0;
    canvas.hairline_h(rect[0] + 1.0, y - 2.0, rect[2] - 2.0, theme.card_border);
    y += 4.0;

    let body = [x, y, w, (max_y - y).max(0.0)];
    match active_tab {
        0 => draw_video_tab(canvas, ctx, panel_bg, body, compact),
        1 => draw_display_tab(canvas, ctx, panel_bg, body, compact),
        2 => draw_audio_tab(canvas, ctx, panel_bg, body, volume_in_left_rail),
        3 => draw_tools_tab(canvas, ctx, panel_bg, body, compact),
        _ => draw_telemetry_tab(canvas, ctx, panel_bg, body),
    }

    canvas.end_region();
}

/// Renders the Bumper Tab Bar with flanking `PromptFont` `LB` and `RB` keycaps and a smooth GPU
/// sliding active tab pill driven by `state.motion.tab_spring`.
fn draw_bumper_tab_bar(
    canvas: &mut Canvas,
    ctx: &PulseCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
    active_tab: usize,
) {
    let theme = &ctx.theme;
    let touch = ctx.metrics.touch;
    let show_bumpers = rect[2] >= 360.0 && (!touch || rect[2] >= 440.0);
    let bump_w = if show_bumpers { 28.0 } else { 0.0 };
    let bump_gap = if show_bumpers { 6.0 } else { 0.0 };

    if show_bumpers {
        let bump_h = rect[3].min(26.0);
        let bump_y = rect[1] + (rect[3] - bump_h) * 0.5;
        let lb_rect = [rect[0], bump_y, bump_w, bump_h];
        let rb_rect = [rect[0] + rect[2] - bump_w, bump_y, bump_w, bump_h];
        for (brect, glyph) in [(lb_rect, icons::prompt::LB), (rb_rect, icons::prompt::RB)] {
            let bbg = theme.cyan().with_alpha(26).blend_over(parent_bg);
            canvas.rounded_rect(brect, 6.0, theme.cyan().with_alpha(26));
            canvas.outline(brect, 6.0, 1.0, theme.cyan().with_alpha(110));
            canvas.prompt_glyph(
                brect,
                15.0,
                glyph,
                safe_ink(theme.cyan(), bbg, &theme.palette),
            );
        }
    }

    let tabs_x = rect[0] + bump_w + bump_gap;
    let tabs_w = (rect[2] - (bump_w + bump_gap) * 2.0).max(0.0);
    let labels = if tabs_w < 370.0 {
        TAB_SHORT
    } else {
        TAB_TITLES
    };
    let tab_ids = ["tab:0", "tab:1", "tab:2", "tab:3", "tab:4"];
    let tab_w = ((tabs_w - GAP * 4.0) / 5.0).floor().max(1.0);

    // Base backing pills for all 5 tabs.
    for (idx, &tab_id) in tab_ids.iter().enumerate() {
        let tx = tabs_x + (idx as f32) * (tab_w + GAP);
        let tw = if idx == 4 {
            (tabs_x + tabs_w - tx).max(tab_w)
        } else {
            tab_w
        };
        let trect = [tx, rect[1], tw, rect[3]];
        let hover = ctx.hover_t(tab_id);
        let fill = if hover > 0.05 {
            ui_kit::lerp_color(
                theme.palette.surface_2.with_alpha(120),
                theme.btn_fill,
                hover,
            )
        } else {
            theme.palette.surface_2.with_alpha(120)
        };
        canvas.rounded_rect(trect, 8.0, fill);
    }

    // Smooth sliding active tab pill driven by `state.motion.tab_spring`.
    let tab_t = if ctx.is_gpu {
        let sp = ctx.state.motion.tab_spring;
        if sp.is_settled() && (sp.target - (active_tab as f32)).abs() > 0.5 {
            active_tab as f32
        } else {
            safe_clamp(sp.current, 0.0, 4.0)
        }
    } else {
        active_tab as f32
    };
    let slide_x = tabs_x + tab_t * (tab_w + GAP);
    let slide_w = if tab_t >= 3.95 {
        (tabs_x + tabs_w - slide_x).max(tab_w)
    } else {
        tab_w
    };
    let slide_rect = [slide_x, rect[1], slide_w, rect[3]];
    let pill_l = theme.magenta().with_alpha(if theme.dark { 78 } else { 54 });
    let pill_r = theme.violet.with_alpha(if theme.dark { 88 } else { 62 });
    if ctx.is_gpu {
        canvas.focus_glow(slide_rect, 8.0, 6.0, theme.magenta().with_alpha(96));
    }
    canvas.grad_h(slide_rect, 8.0, pill_l, pill_r);
    canvas.outline(slide_rect, 8.0, 1.25, theme.magenta());

    // Foreground labels, focus outlines, and Inspect tags for all 5 tabs.
    for idx in 0..5 {
        let tx = tabs_x + (idx as f32) * (tab_w + GAP);
        let tw = if idx == 4 {
            (tabs_x + tabs_w - tx).max(tab_w)
        } else {
            tab_w
        };
        let trect = [tx, rect[1], tw, rect[3]];
        let focused = ctx.focused_id == Some(tab_ids[idx]);
        let active = active_tab == idx;

        if ctx.is_gpu && focused {
            canvas.focus_glow(trect, 8.0, 8.0, theme.cyan().with_alpha(150));
        }
        if focused {
            canvas.outline(trect, 8.0, 2.0, theme.cyan());
        }

        let bg_opaque = if active {
            pill_l.lerp(pill_r, 0.5).blend_over(parent_bg)
        } else {
            theme
                .palette
                .surface_2
                .with_alpha(120)
                .blend_over(parent_bg)
        };
        let fg = if active || focused {
            safe_ink(theme.palette.text_primary, bg_opaque, &theme.palette)
        } else {
            safe_ink(theme.palette.text_secondary, bg_opaque, &theme.palette)
        };
        draw_fitted_face(
            canvas,
            [tx + 4.0, rect[1] + 2.0, (tw - 8.0).max(0.0), rect[3] - 4.0],
            if touch { 11.5 } else { 11.0 },
            if active { Face::Bold } else { Face::Regular },
            fg,
            TextAlign::Center,
            labels[idx],
        );

        canvas.tag_element(
            tab_ids[idx],
            ElementRole::Tab,
            labels[idx],
            trect,
            focused,
            true,
            Some(fg),
            Some(bg_opaque),
        );
    }
}

/// Renders Tab 0 (`Video`): file-driven Activity Profiles, dual-mode Transport selector, real
/// Encoder dropdown + direct encoder chips, Rate Control direct chips, draggable Bitrate /
/// Framerate / CRF sliders, and animated color/turbo/paint-over toggle switches.
fn draw_video_tab(
    canvas: &mut Canvas,
    ctx: &PulseCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
    compact: bool,
) {
    let state = ctx.state;
    let theme = &ctx.theme;
    let x = rect[0];
    let mut y = rect[1];
    let w = rect[2];
    let max_y = rect[1] + rect[3];
    let row_h = ctx.btn_h();
    let chip_h = if ctx.metrics.touch {
        TOUCH_MIN_PX
    } else {
        26.0
    };
    let slider_h = if ctx.metrics.touch {
        TOUCH_MIN_PX
    } else {
        36.0
    };
    let inner_gap = if ctx.metrics.touch { 5.0 } else { 4.0 };
    let font_size = if ctx.metrics.touch { 11.5 } else { 10.5 };

    // 1. 1-Click Activity Profiles (`preset:<id>`).
    if !state.presets.presets.is_empty() {
        let show_card = !compact && !ctx.metrics.touch && rect[3] >= 240.0;
        let block_h = if show_card {
            12.0 + 13.0 + 4.0 + chip_h
        } else {
            row_h
        };
        if y + block_h <= max_y + 0.5 {
            let (row_bg, row_rect) = if show_card {
                draw_section_card(canvas, theme, [x, y, w, block_h]);
                ui_kit::section_kicker(
                    canvas,
                    [x + 8.0, y + 6.0, (w - 16.0).max(0.0), 13.0],
                    "1-CLICK ACTIVITY PROFILES",
                    Some(("Presets", theme.palette.text_muted)),
                    safe_ink(
                        theme.palette.text_secondary,
                        theme.card_opaque(),
                        &theme.palette,
                    ),
                );
                (
                    theme.card_opaque(),
                    [x + 8.0, y + 23.0, (w - 16.0).max(0.0), chip_h],
                )
            } else {
                (parent_bg, [x, y, w, row_h])
            };
            draw_presets_row(canvas, ctx, row_bg, row_rect, font_size);
            y += block_h + 6.0;
        }
    }

    let active_encoder = state
        .settings
        .resolve("encoder", &ctx.cond)
        .value
        .as_str()
        .unwrap_or("h264enc")
        .to_owned();
    let is_jpeg = active_encoder.eq_ignore_ascii_case("jpeg");
    let show_transport = ctx.flags.enable_dual_mode;
    let show_encoder = state.is_setting_visible("encoder");
    let rate_controls = state.allowed_rate_controls();
    let show_rate_control = ctx.flags.enable_rate_control
        && !is_jpeg
        && state.is_setting_visible("rate_control_mode")
        && !rate_controls.is_empty();

    let encoders = state.allowed_encoders();
    let enc_cols: usize = if (ctx.metrics.touch && w < 380.0) || w < 360.0 {
        3
    } else {
        encoders.len().clamp(1, 6)
    };
    let enc_rows = if show_encoder && !encoders.is_empty() {
        encoders.len().div_ceil(enc_cols)
    } else {
        0
    };

    // Card A: Transport, Encoder & Rate Sliders.
    let card_pad = if compact { 6.0 } else { 8.0 };
    let header_h = if compact || ctx.metrics.touch {
        0.0
    } else {
        15.0
    };

    let rem_h = (max_y - y).max(0.0);
    if rem_h < row_h {
        return;
    }

    let pipe_card_bg = if compact {
        parent_bg
    } else {
        theme.card_opaque()
    };
    let cx = if compact { x } else { x + card_pad };
    let cw = if compact {
        w
    } else {
        (w - card_pad * 2.0).max(0.0)
    };

    let show_bitrate = state.is_setting_visible("video_bitrate") && !is_jpeg;
    let show_fps = state.is_setting_visible("framerate");
    let show_crf = state.is_setting_visible("video_crf") && !is_jpeg;
    let show_jpeg_q = is_jpeg
        && state.snapshot.transport == TransportKind::WebSockets
        && state.is_setting_visible("jpeg_quality");

    // Build exact content height for Card A (no trailing gap) so Card B sits cleanly below it.
    let mut rows_a: Vec<f32> = Vec::with_capacity(8);
    if show_transport {
        rows_a.push(chip_h);
    }
    if show_encoder {
        rows_a.push(row_h);
        if enc_rows > 0 {
            rows_a.push((enc_rows as f32) * chip_h + ((enc_rows.saturating_sub(1)) as f32) * GAP);
        }
    }
    if show_rate_control {
        rows_a.push(chip_h);
    }
    if show_bitrate {
        rows_a.push(slider_h);
    }
    if show_fps {
        rows_a.push(slider_h);
    }
    if show_crf {
        rows_a.push(slider_h);
    }
    if show_jpeg_q {
        rows_a.push(slider_h);
    }

    if !rows_a.is_empty() {
        let mut inner_a = if header_h > 0.0 { header_h + 5.0 } else { 0.0 };
        for (idx, h) in rows_a.iter().copied().enumerate() {
            if idx > 0 {
                inner_a += inner_gap;
            }
            inner_a += h;
        }
        let planned_a = if compact {
            inner_a
        } else {
            card_pad * 2.0 + inner_a
        };

        let card_a_h = planned_a.min(rem_h);
        if !compact {
            draw_section_card(canvas, theme, [x, y, w, card_a_h]);
        }

        let mut cy = if compact { y } else { y + card_pad };
        let card_a_limit = if compact {
            max_y
        } else {
            y + card_a_h - card_pad
        };

        if header_h > 0.0 && cy + header_h <= card_a_limit {
            let tag = if show_transport {
                Some(("DUAL-MODE", theme.cyan()))
            } else {
                Some((transport_label(state.snapshot.transport), theme.cyan()))
            };
            ui_kit::section_kicker(
                canvas,
                [cx, cy, cw, header_h],
                "CODEC & STREAM PIPELINE",
                tag,
                safe_ink(theme.palette.text_secondary, pipe_card_bg, &theme.palette),
            );
            cy += header_h + 5.0;
        }

        // Streaming Transport (`set:transport:websockets` / `set:transport:webrtc`) ONLY when `r.enable_dual_mode`.
        if show_transport && cy + chip_h <= card_a_limit + 0.5 {
            let transport_items = [
                ActionItem {
                    id: "set:transport:websockets".to_owned(),
                    label: "WebSockets".to_owned(),
                    role: ElementRole::Chip,
                    active: state.snapshot.transport == TransportKind::WebSockets,
                    danger: false,
                    emerald: false,
                    icon: None,
                },
                ActionItem {
                    id: "set:transport:webrtc".to_owned(),
                    label: "WebRTC".to_owned(),
                    role: ElementRole::Chip,
                    active: state.snapshot.transport == TransportKind::WebRtc,
                    danger: false,
                    emerald: false,
                    icon: None,
                },
            ];
            draw_action_row(
                canvas,
                ctx,
                pipe_card_bg,
                [cx, cy, cw, chip_h],
                &transport_items,
                10.0,
            );
            cy += chip_h + inner_gap;
        }

        // Real Encoder Dropdown (`dropdown:open:encoder`) + Direct-Select Encoder Chips (`set:encoder:*`).
        if show_encoder && cy + row_h <= card_a_limit + 0.5 {
            draw_dropdown_trigger_row(
                canvas,
                ctx,
                pipe_card_bg,
                [cx, cy, cw, row_h],
                "dropdown:open:encoder",
                "Video Encoder",
                &encoder_display_name(&active_encoder),
                font_size,
            );
            cy += row_h + inner_gap;
        }

        if show_encoder && !encoders.is_empty() {
            let grid_h = (enc_rows as f32) * chip_h + ((enc_rows.saturating_sub(1)) as f32) * GAP;
            if cy + grid_h <= card_a_limit + 0.5 {
                let enc_items: Vec<ActionItem> = encoders
                    .iter()
                    .map(|enc| ActionItem {
                        id: format!("set:encoder:{enc}"),
                        label: encoder_chip_name(enc),
                        role: ElementRole::Chip,
                        active: active_encoder.eq_ignore_ascii_case(enc),
                        danger: false,
                        emerald: false,
                        icon: None,
                    })
                    .collect();
                draw_action_grid(
                    canvas,
                    ctx,
                    pipe_card_bg,
                    [cx, cy, cw, grid_h],
                    &enc_items,
                    enc_cols,
                    chip_h,
                    9.5,
                );
                cy += grid_h + inner_gap;
            }
        }

        // Rate Control direct buttons (`set:rate_control_mode:cbr` / `crf`) when enabled & != jpeg.
        if show_rate_control && cy + chip_h <= card_a_limit + 0.5 {
            let rc_resolved = state.settings.resolve("rate_control_mode", &ctx.cond);
            let cur_rc = rc_resolved.value.as_str().unwrap_or("cbr");
            let rc_items: Vec<ActionItem> = rate_controls
                .into_iter()
                .map(|mode| {
                    let lbl = match mode.as_str() {
                        "cbr" => "CBR · Bitrate",
                        "crf" => "CRF · Quality",
                        "vbr" => "VBR · Variable",
                        other => other,
                    };
                    ActionItem {
                        id: format!("set:rate_control_mode:{mode}"),
                        label: lbl.to_owned(),
                        role: ElementRole::Chip,
                        active: cur_rc.eq_ignore_ascii_case(&mode),
                        danger: false,
                        emerald: false,
                        icon: None,
                    }
                })
                .collect();
            if !rc_items.is_empty() {
                draw_action_row(
                    canvas,
                    ctx,
                    pipe_card_bg,
                    [cx, cy, cw, chip_h],
                    &rc_items,
                    9.5,
                );
                cy += chip_h + inner_gap;
            }
        }

        // Draggable Video Sliders (`ElementRole::Slider`, `widgets::slider_fraction_for_setting`).
        if show_bitrate && cy + slider_h <= card_a_limit + 0.5 {
            let kbps = state
                .settings
                .resolve("video_bitrate", &ctx.cond)
                .value
                .as_f64()
                .unwrap_or(8_000.0);
            let val_str = if kbps >= 1000.0 {
                format!("{:.1} Mbps", kbps / 1000.0)
            } else {
                format!("{kbps:.0} kbps")
            };
            draw_slider_row(
                canvas,
                ctx,
                pipe_card_bg,
                [cx, cy, cw, slider_h],
                "control:video.bitrate",
                "Video Bitrate",
                &val_str,
                widgets::slider_fraction_for_setting("video_bitrate", state),
                font_size,
            );
            cy += slider_h + inner_gap;
        }

        if show_fps && cy + slider_h <= card_a_limit + 0.5 {
            let fps = state
                .settings
                .resolve("framerate", &ctx.cond)
                .value
                .as_f64()
                .unwrap_or(60.0);
            let val_str = format!("{fps:.0} fps");
            draw_slider_row(
                canvas,
                ctx,
                pipe_card_bg,
                [cx, cy, cw, slider_h],
                "control:video.framerate",
                "Target Framerate",
                &val_str,
                widgets::slider_fraction_for_setting("framerate", state),
                font_size,
            );
            cy += slider_h + inner_gap;
        }

        if show_crf && cy + slider_h <= card_a_limit + 0.5 {
            let crf = state
                .settings
                .resolve("video_crf", &ctx.cond)
                .value
                .as_f64()
                .unwrap_or(25.0);
            let val_str = format!("CRF {crf:.0}");
            draw_slider_row(
                canvas,
                ctx,
                pipe_card_bg,
                [cx, cy, cw, slider_h],
                "control:video.crf",
                "Quality (CRF)",
                &val_str,
                widgets::slider_fraction_for_setting("video_crf", state),
                font_size,
            );
            cy += slider_h + inner_gap;
        }

        if show_jpeg_q && cy + slider_h <= card_a_limit + 0.5 {
            let jq = state
                .settings
                .resolve("jpeg_quality", &ctx.cond)
                .value
                .as_f64()
                .unwrap_or(40.0);
            let val_str = format!("{jq:.0}%");
            draw_slider_row(
                canvas,
                ctx,
                pipe_card_bg,
                [cx, cy, cw, slider_h],
                "control:video.jpeg_quality",
                "JPEG Quality",
                &val_str,
                widgets::slider_fraction_for_setting("jpeg_quality", state),
                font_size,
            );
            cy += slider_h + inner_gap;
        }

        y = if compact { cy } else { y + card_a_h + 6.0 };
    }

    // Card B: Conditional `toggle_switch_animated` rows gated on `state.is_setting_visible(...)`
    // (FullColor 4:4:4, 10-bit Color, Turbo, Use Paint-Overs, Lossless Still, Use CPU).
    let visible_toggles = visible_video_toggles(state);

    let rem_b = (max_y - y).max(0.0);
    let tog_h = if ctx.metrics.touch {
        TOUCH_MIN_PX
    } else {
        29.0
    };
    if visible_toggles.is_empty() || rem_b < tog_h {
        return;
    }

    let use_card_b = !compact && rem_b >= card_pad * 2.0 + 18.0 + tog_h;
    let bx = if use_card_b { x + card_pad } else { x };
    let bw = if use_card_b {
        (w - card_pad * 2.0).max(0.0)
    } else {
        w
    };
    let cols: usize = if !compact && !ctx.metrics.touch && bw >= 380.0 {
        2
    } else {
        1
    };
    let rows = visible_toggles.len().div_ceil(cols);
    let grid_h = (rows as f32) * tog_h + ((rows.saturating_sub(1)) as f32) * inner_gap;
    let card_b_h = if use_card_b {
        (card_pad * 2.0 + 18.0 + grid_h).min(rem_b)
    } else {
        grid_h.min(rem_b)
    };

    let b_bg = if use_card_b {
        draw_section_card(canvas, theme, [x, y, w, card_b_h]);
        theme.card_opaque()
    } else {
        parent_bg
    };
    let mut by = if use_card_b { y + card_pad } else { y };
    let b_limit = if use_card_b {
        y + card_b_h - card_pad
    } else {
        max_y
    };

    if use_card_b && by + 16.0 <= b_limit {
        ui_kit::section_kicker(
            canvas,
            [bx, by, bw, 14.0],
            "COLOR, TURBO & STILL REFINEMENT",
            Some(("Live Knobs", theme.palette.text_muted)),
            safe_ink(theme.palette.text_secondary, b_bg, &theme.palette),
        );
        by += 18.0;
    }

    let col_w = if cols == 2 {
        ((bw - GAP) * 0.5).floor().max(1.0)
    } else {
        bw
    };
    for chunk in visible_toggles.chunks(cols) {
        if by + tog_h > b_limit + 0.5 {
            break;
        }
        if cols == 2 && chunk.len() == 2 {
            for (c_idx, &(id, key, label)) in chunk.iter().enumerate() {
                let cx_i = bx + (c_idx as f32) * (col_w + GAP);
                let cw_i = if c_idx == 1 {
                    (bx + bw - cx_i).max(col_w)
                } else {
                    col_w
                };
                let is_on = state
                    .settings
                    .resolve(key, &ctx.cond)
                    .value
                    .as_bool()
                    .unwrap_or(false);
                draw_toggle_row(
                    canvas,
                    ctx,
                    b_bg,
                    [cx_i, by, cw_i, tog_h],
                    id,
                    key,
                    label,
                    is_on,
                    font_size,
                );
            }
        } else if let Some(&(id, key, label)) = chunk.first() {
            let is_on = state
                .settings
                .resolve(key, &ctx.cond)
                .value
                .as_bool()
                .unwrap_or(false);
            draw_toggle_row(
                canvas,
                ctx,
                b_bg,
                [bx, by, bw, tog_h],
                id,
                key,
                label,
                is_on,
                font_size,
            );
        }
        by += tog_h + inner_gap;
    }
}

/// Renders Tab 1 (`Display`): prominent Add Second Display launcher, real DPI & Resolution
/// dropdown triggers, and Display/Input animated toggle switches gated on `is_setting_visible`.
fn draw_display_tab(
    canvas: &mut Canvas,
    ctx: &PulseCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
    compact: bool,
) {
    if rect[2] < 40.0 || rect[3] < 24.0 {
        return;
    }
    let state = ctx.state;
    let theme = &ctx.theme;
    let row_h = ctx.btn_h();
    let font_size = if ctx.metrics.touch { 11.5 } else { 10.5 };
    let gap = 5.0;

    let card_h = display_tab_content_height(ctx, rect[2], rect[3], compact);
    let use_card = !compact && rect[3] >= 160.0;
    let card_rect = [rect[0], rect[1], rect[2], card_h];
    let bg = if use_card {
        draw_section_card(canvas, theme, card_rect);
        theme.card_opaque()
    } else {
        parent_bg
    };
    let pad = if use_card { 9.0 } else { 0.0 };
    let x = card_rect[0] + pad;
    let w = (card_rect[2] - pad * 2.0).max(0.0);
    let mut y = card_rect[1] + pad;
    let max_y = card_rect[1] + card_rect[3] - pad;

    if use_card && y + 18.0 <= max_y {
        ui_kit::section_kicker(
            canvas,
            [x, y, w, 15.0],
            "DISPLAY & INPUT PIPELINE",
            Some(("Per-Display", theme.cyan())),
            safe_ink(theme.palette.text_secondary, bg, &theme.palette),
        );
        y += 20.0;
    }

    // Prominent Add Second Display button when `!r.is_secondary_display && r.second_screen`.
    if !ctx.flags.is_secondary_display && ctx.flags.second_screen && y + row_h <= max_y + 0.5 {
        let btn_h = if ctx.metrics.touch {
            TOUCH_MIN_PX
        } else {
            34.0
        };
        if y + btn_h <= max_y + 0.5 {
            draw_pill_button(
                canvas,
                ctx,
                bg,
                [x, y, w, btn_h],
                "display2:open_picker",
                "Add Second Display",
                PillStyle {
                    role: ElementRole::Button,
                    focused: ctx.focused_id == Some("display2:open_picker"),
                    active: true,
                    danger: false,
                    emerald: false,
                    icon: Some(icons::ui::MONITOR),
                    font_size: 11.0,
                },
            );
            y += btn_h + gap;
        }
    }

    // Real DPI scaling dropdown (`dropdown:open:scaling_dpi`).
    if state.is_setting_visible("scaling_dpi") && y + row_h <= max_y + 0.5 {
        let dpi = state
            .settings
            .resolve("scaling_dpi", &ctx.cond)
            .value
            .as_u64()
            .unwrap_or(96);
        let pct = ((dpi as f64 / 96.0) * 100.0).round() as u32;
        let val = format!("{pct}% ({dpi} DPI)");
        draw_dropdown_trigger_row(
            canvas,
            ctx,
            bg,
            [x, y, w, row_h],
            "dropdown:open:scaling_dpi",
            "Desktop Scaling",
            &val,
            font_size,
        );
        y += row_h + gap;
    }

    // Real Resolution dropdown (`dropdown:open:resolution`).
    if state.is_setting_visible("manual_resolution") && y + row_h <= max_y + 0.5 {
        let manual = state
            .settings
            .resolve("manual_resolution", &ctx.cond)
            .value
            .as_bool()
            .unwrap_or(false);
        let val = if manual {
            let mw = state
                .settings
                .resolve("manual_width", &ctx.cond)
                .value
                .as_u64()
                .unwrap_or(1920);
            let mh = state
                .settings
                .resolve("manual_height", &ctx.cond)
                .value
                .as_u64()
                .unwrap_or(1080);
            format!("{mw}x{mh}")
        } else {
            "Match Window".to_owned()
        };
        draw_dropdown_trigger_row(
            canvas,
            ctx,
            bg,
            [x, y, w, row_h],
            "dropdown:open:resolution",
            "Resolution",
            &val,
            font_size,
        );
        y += row_h + gap;
    }

    // Native desktop Grab / Release Hotkey selector (omitted on web and mobile).
    if state.show_grab_shortcut_selector() {
        let chip_h = if ctx.metrics.touch {
            TOUCH_MIN_PX
        } else {
            26.0
        };
        let cols: usize = if w >= 390.0 {
            4
        } else if w >= 180.0 {
            2
        } else {
            1
        };
        let rows = GRAB_SHORTCUT_PRESETS.len().div_ceil(cols);
        let grid_h = (rows as f32) * chip_h + (rows.saturating_sub(1) as f32) * gap;
        let block_h = 18.0 + grid_h;
        if y + block_h <= max_y + 0.5 {
            let badge = state.grab_shortcut_badge();
            ui_kit::section_kicker(
                canvas,
                [x, y, w, 14.0],
                "GRAB / RELEASE HOTKEY",
                Some((&badge, safe_ink(theme.cyan(), bg, &theme.palette))),
                safe_ink(theme.palette.text_secondary, bg, &theme.palette),
            );
            y += 18.0;
            for chunk in GRAB_SHORTCUT_PRESETS.chunks(cols) {
                let n = chunk.len();
                let item_w = ((w - gap * (n.saturating_sub(1) as f32)) / (n as f32)).max(1.0);
                for (c_idx, &preset) in chunk.iter().enumerate() {
                    let bx = x + (c_idx as f32) * (item_w + gap);
                    let bw = if c_idx + 1 == n {
                        (x + w - bx).max(item_w)
                    } else {
                        item_w
                    };
                    let btn_id = format!("set:grab_shortcut:{preset}");
                    draw_pill_button(
                        canvas,
                        ctx,
                        bg,
                        [bx, y, bw, chip_h],
                        &btn_id,
                        preset,
                        PillStyle {
                            role: ElementRole::Chip,
                            focused: ctx.focused_id == Some(btn_id.as_str()),
                            active: state.is_grab_shortcut_preset_active(preset),
                            danger: false,
                            emerald: false,
                            icon: None,
                            font_size: if ctx.metrics.touch { 11.0 } else { 10.0 },
                        },
                    );
                }
                y += chip_h + gap;
            }
        }
    }

    // Display & Input animated toggle switches gated on `is_setting_visible`.
    let is_mobile = state.snapshot.capabilities.is_mobile;
    let toggles: [(&str, &str, &str, bool); 8] = [
        (
            "control:display.hidpi",
            "use_css_scaling",
            "HiDPI / CSS Scaling",
            true,
        ),
        (
            "control:display.scale_locally",
            "scaleLocallyManual",
            "Scale Locally",
            true,
        ),
        (
            "control:display.anti_aliasing",
            "anti_aliasing",
            "Anti-Aliasing",
            true,
        ),
        (
            "control:display.force_aligned_resolution",
            "force_aligned_resolution",
            "Aligned Resolution",
            true,
        ),
        (
            "control:display.hide_on_blur",
            "hide_on_blur",
            "Hide Cursor on Blur",
            !is_mobile,
        ),
        (
            "control:input.raw_pointer_motion",
            "raw_pointer_motion",
            "Raw Pointer Motion",
            !is_mobile,
        ),
        (
            "control:input.browser_cursors",
            "use_browser_cursors",
            "Native Cursor Styles",
            true,
        ),
        (
            "control:input.trackpad_mode",
            "trackpad_mode",
            "Trackpad Mode",
            ctx.flags.trackpad,
        ),
    ];

    for (id, key, label, cap_ok) in toggles {
        if !cap_ok || !state.is_setting_visible(key) {
            continue;
        }
        if y + row_h > max_y + 0.5 {
            break;
        }
        let is_on = state
            .settings
            .resolve(key, &ctx.cond)
            .value
            .as_bool()
            .unwrap_or(false);
        draw_toggle_row(
            canvas,
            ctx,
            bg,
            [x, y, w, row_h],
            id,
            key,
            label,
            is_on,
            font_size,
        );
        y += row_h + gap;
    }
}

/// Renders Tab 2 (`Audio`): draggable Opus audio bitrate slider, real Audio Input & Audio Output
/// device dropdown triggers, mute switch, and optional webcam codec selector.
fn draw_audio_tab(
    canvas: &mut Canvas,
    ctx: &PulseCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
    volume_in_left_rail: bool,
) {
    if rect[2] < 40.0 || rect[3] < 24.0 {
        return;
    }
    let state = ctx.state;
    let theme = &ctx.theme;
    let row_h = ctx.btn_h();
    let slider_h = if ctx.metrics.touch {
        TOUCH_MIN_PX
    } else {
        40.0
    };
    let font_size = if ctx.metrics.touch { 11.5 } else { 10.5 };
    let gap = 6.0;

    let card_h = audio_tab_content_height(ctx, rect[3], volume_in_left_rail);
    let use_card = rect[3] >= 150.0;
    let card_rect = [rect[0], rect[1], rect[2], card_h];
    let bg = if use_card {
        draw_section_card(canvas, theme, card_rect);
        theme.card_opaque()
    } else {
        parent_bg
    };
    let pad = if use_card { 9.0 } else { 0.0 };
    let x = card_rect[0] + pad;
    let w = (card_rect[2] - pad * 2.0).max(0.0);
    let mut y = card_rect[1] + pad;
    let max_y = card_rect[1] + card_rect[3] - pad;

    if use_card && y + 18.0 <= max_y {
        ui_kit::section_kicker(
            canvas,
            [x, y, w, 15.0],
            "AUDIO & DEVICE PIPELINE",
            Some(("Opus / WebAudio", theme.pink_hi)),
            safe_ink(theme.palette.text_secondary, bg, &theme.palette),
        );
        y += 20.0;
    }

    // Draggable Audio Bitrate slider (`control:audio.bitrate`).
    if state.is_setting_visible("audio_bitrate") && y + slider_h <= max_y + 0.5 {
        let bps = state
            .settings
            .resolve("audio_bitrate", &ctx.cond)
            .value
            .as_f64()
            .unwrap_or(128_000.0);
        let kbps = if bps > 1024.0 { bps / 1000.0 } else { bps };
        let val_str = format!("{kbps:.0} kbps");
        draw_slider_row(
            canvas,
            ctx,
            bg,
            [x, y, w, slider_h],
            "control:audio.bitrate",
            "Audio Bitrate",
            &val_str,
            widgets::slider_fraction_for_setting("audio_bitrate", state),
            font_size,
        );
        y += slider_h + gap;
    }

    // Include draggable Volume slider here on compact/portrait layouts where Left Rail omits it.
    if !volume_in_left_rail && y + slider_h <= max_y + 0.5 {
        let vol_frac = widgets::slider_fraction_for_setting("audio_volume", state);
        let vol_str = format!("{:.0}%", (vol_frac * 100.0).round());
        draw_slider_row(
            canvas,
            ctx,
            bg,
            [x, y, w, slider_h],
            "control:audio.volume",
            "Stream Volume",
            &vol_str,
            vol_frac,
            font_size,
        );
        y += slider_h + gap;
    }

    // Real Audio Output device dropdown (`dropdown:open:audio_output`).
    if y + row_h <= max_y + 0.5 {
        let out_lbl = resolve_audio_device_label(
            &state.audio_devices.outputs,
            &state.audio_devices.selected_output,
        );
        draw_dropdown_trigger_row(
            canvas,
            ctx,
            bg,
            [x, y, w, row_h],
            "dropdown:open:audio_output",
            "Audio Output",
            &out_lbl,
            font_size,
        );
        y += row_h + gap;
    }

    // Real Audio Input device dropdown (`dropdown:open:audio_input`).
    if y + row_h <= max_y + 0.5 {
        let in_lbl = resolve_audio_device_label(
            &state.audio_devices.inputs,
            &state.audio_devices.selected_input,
        );
        draw_dropdown_trigger_row(
            canvas,
            ctx,
            bg,
            [x, y, w, row_h],
            "dropdown:open:audio_input",
            "Audio Input",
            &in_lbl,
            font_size,
        );
        y += row_h + gap;
    }

    // Mute switch (`control:audio.mute`).
    if y + row_h <= max_y + 0.5 {
        let muted = state
            .settings
            .resolve("audio.mute", &ctx.cond)
            .value
            .as_bool()
            .unwrap_or(false);
        draw_toggle_row(
            canvas,
            ctx,
            bg,
            [x, y, w, row_h],
            "control:audio.mute",
            "audio.mute",
            "Mute Stream Audio",
            muted,
            font_size,
        );
        y += row_h + gap;
    }

    // Optional Webcam Encoder dropdown (`dropdown:open:webcam_encoder`).
    if ctx.flags.webcam_toggle
        && state.is_setting_visible("webcam_encoder")
        && y + row_h <= max_y + 0.5
    {
        let wenc = state
            .settings
            .resolve("webcam_encoder", &ctx.cond)
            .value
            .as_str()
            .unwrap_or("auto")
            .to_uppercase();
        draw_dropdown_trigger_row(
            canvas,
            ctx,
            bg,
            [x, y, w, row_h],
            "dropdown:open:webcam_encoder",
            "Webcam Codec",
            &wenc,
            font_size,
        );
    }
}

/// Renders Tab 3 (`Tools`): Appearance (direct translucency, Dark/Light toggle, policy-gated
/// Theme Switcher), Live Gamepad Visualizer with real `state.live_gamepads`, Sharing links, and
/// P1-P4 Viewer Grants.
fn draw_tools_tab(
    canvas: &mut Canvas,
    ctx: &PulseCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
    compact: bool,
) {
    let state = ctx.state;
    let theme = &ctx.theme;
    let x = rect[0];
    let mut y = rect[1];
    let w = rect[2];
    let max_y = rect[1] + rect[3];
    let row_h = ctx.btn_h();
    let chip_h = if ctx.metrics.touch {
        TOUCH_MIN_PX
    } else {
        28.0
    };
    let font_size = if ctx.metrics.touch { 11.5 } else { 10.5 };
    let gap = 6.0;
    let card_pad = 8.0;

    // 1. APPEARANCE CARD: Direct Translucency (`set:translucency:0..3`), Dark/Light (`theme:toggle`),
    // and policy-gated Theme Switcher (`shell:*`, ONLY when `state.shell_policy.can_switch()`).
    let can_switch = state.shell_policy.can_switch();
    let app_rows_h =
        chip_h + 5.0 + row_h + 5.0 + row_h + if can_switch { 5.0 + chip_h } else { 0.0 };
    let app_card_h = if compact {
        app_rows_h
    } else {
        card_pad * 2.0 + 15.0 + 5.0 + app_rows_h
    };
    if y + chip_h <= max_y + 0.5 {
        let actual_h = app_card_h.min(max_y - y);
        let app_bg = if compact {
            parent_bg
        } else {
            draw_section_card(canvas, theme, [x, y, w, actual_h]);
            theme.card_opaque()
        };
        let ax = if compact { x } else { x + card_pad };
        let aw = if compact {
            w
        } else {
            (w - card_pad * 2.0).max(0.0)
        };
        let mut ay = if compact { y } else { y + card_pad };
        let a_limit = if compact {
            max_y
        } else {
            y + actual_h - card_pad
        };

        if !compact && ay + 15.0 <= a_limit {
            ui_kit::section_kicker(
                canvas,
                [ax, ay, aw, 14.0],
                "APPEARANCE & THEME",
                Some((
                    if state.theme_dark { "Dark" } else { "Light" },
                    theme.palette.text_muted,
                )),
                safe_ink(theme.palette.text_secondary, app_bg, &theme.palette),
            );
            ay += 19.0;
        }

        // Direct Translucency (`set:translucency:0..3`).
        if ay + chip_h <= a_limit + 0.5 {
            let active_idx = active_translucency_index(state.translucency);
            let trans_items: Vec<ActionItem> = TRANSLUCENCY_TIERS
                .iter()
                .map(|&(id, lbl, idx)| ActionItem {
                    id: id.to_owned(),
                    label: lbl.to_owned(),
                    role: ElementRole::Chip,
                    active: active_idx == idx,
                    danger: false,
                    emerald: false,
                    icon: None,
                })
                .collect();
            draw_action_row(canvas, ctx, app_bg, [ax, ay, aw, chip_h], &trans_items, 9.5);
            ay += chip_h + 5.0;
        }

        // Dark / Light toggle (`theme:toggle`).
        if ay + row_h <= a_limit + 0.5 {
            draw_toggle_row(
                canvas,
                ctx,
                app_bg,
                [ax, ay, aw, row_h],
                "theme:toggle",
                "theme_dark",
                if state.theme_dark {
                    "Dark Theme"
                } else {
                    "Light Theme"
                },
                state.theme_dark,
                font_size,
            );
            ay += row_h + 5.0;
        }

        // Auto-Hide Activator Pill toggle (`activator:auto_hide`).
        if ay + row_h <= a_limit + 0.5 {
            draw_toggle_row(
                canvas,
                ctx,
                app_bg,
                [ax, ay, aw, row_h],
                "activator:auto_hide",
                "activator_auto_hide",
                "Auto-Hide Pill",
                state.activator.auto_hide,
                font_size,
            );
            ay += row_h + 5.0;
        }

        // Theme / Style Switcher (`shell:*`), ONLY when `state.shell_policy.can_switch()`.
        if can_switch && ay + chip_h <= a_limit + 0.5 {
            draw_shell_switcher_row(canvas, ctx, app_bg, [ax, ay, aw, chip_h], font_size);
        }

        y += actual_h + gap;
    }

    // 2. LIVE GAMEPAD VISUALIZER (when `r.gamepads`).
    if ctx.flags.gamepads && y + chip_h <= max_y + 0.5 {
        let has_pads = !state.live_gamepads.is_empty();
        let min_viz_h = if has_pads { 86.0 } else { 44.0 };
        let full_gp_h = card_pad * 2.0 + 16.0 + 4.0 + chip_h + 6.0 + min_viz_h;
        let show_viz = !compact && (max_y - y) + 0.5 >= full_gp_h;
        let viz_h = if show_viz { min_viz_h } else { 0.0 };
        let gp_card_h = if compact {
            chip_h
        } else {
            card_pad * 2.0 + 16.0 + 4.0 + chip_h + if show_viz { 6.0 + viz_h } else { 0.0 }
        };
        if y + gp_card_h <= max_y + 0.5 {
            let gp_bg = if compact {
                parent_bg
            } else {
                draw_section_card(canvas, theme, [x, y, w, gp_card_h]);
                theme.card_opaque()
            };
            let gx = if compact { x } else { x + card_pad };
            let gw = if compact {
                w
            } else {
                (w - card_pad * 2.0).max(0.0)
            };
            let mut gy = if compact { y } else { y + card_pad };

            if !compact {
                let pad_tag = if has_pads {
                    format!("{} Connected", state.live_gamepads.len())
                } else {
                    "Standby".to_owned()
                };
                ui_kit::section_kicker(
                    canvas,
                    [gx, gy, gw, 14.0],
                    "GAMEPADS & LIVE INPUT",
                    Some((&pad_tag, theme.emerald())),
                    safe_ink(theme.palette.text_secondary, gp_bg, &theme.palette),
                );
                gy += 18.0;
            }

            let gp_items = [
                ActionItem {
                    id: "gamepad:touch_toggle".to_owned(),
                    label: if state.touch_gamepad_open {
                        "Touch Pad: ON".to_owned()
                    } else {
                        "Touch Pad".to_owned()
                    },
                    role: ElementRole::Toggle,
                    active: state.touch_gamepad_open,
                    danger: false,
                    emerald: true,
                    icon: Some(icons::ui::GAMEPAD),
                },
                ActionItem {
                    id: "gamepad:rumble_toggle".to_owned(),
                    label: if state.gamepad_rumble {
                        "Rumble: ON".to_owned()
                    } else {
                        "Rumble: OFF".to_owned()
                    },
                    role: ElementRole::Toggle,
                    active: state.gamepad_rumble,
                    danger: false,
                    emerald: true,
                    icon: Some(icons::ui::ACTIVITY),
                },
            ];
            draw_action_row(canvas, ctx, gp_bg, [gx, gy, gw, chip_h], &gp_items, 10.0);
            gy += chip_h + 6.0;

            if show_viz {
                let viz_rect = [gx, gy, gw, viz_h];
                if let Some(pad) = state.live_gamepads.first() {
                    canvas.rounded_rect(viz_rect, 8.0, theme.recess_fill);
                    canvas.outline(viz_rect, 8.0, 1.0, theme.card_border);
                    let pad_title = if pad.name.is_empty() {
                        format!("Controller {}", pad.index + 1)
                    } else {
                        pad.name.clone()
                    };
                    let rec_bg = theme.recess_fill.blend_over(gp_bg);
                    draw_fitted_face(
                        canvas,
                        [gx + 8.0, gy + 3.0, gw - 16.0, 13.0],
                        9.5,
                        Face::MonoBold,
                        safe_ink(theme.emerald(), rec_bg, &theme.palette),
                        TextAlign::Left,
                        &pad_title,
                    );
                    ui_kit::live_gamepad_visualizer(
                        canvas,
                        [gx + 10.0, gy + 17.0, gw - 20.0, (viz_h - 21.0).max(28.0)],
                        pad,
                        &theme.palette,
                    );
                    canvas.tag_element(
                        "selkies_live_gamepad",
                        ElementRole::Chart,
                        &pad_title,
                        viz_rect,
                        false,
                        false,
                        Some(theme.palette.text_primary),
                        Some(rec_bg),
                    );
                } else {
                    let rec_bg = theme.recess_fill.blend_over(gp_bg);
                    canvas.rounded_rect(viz_rect, 8.0, theme.recess_fill);
                    canvas.outline(viz_rect, 8.0, 1.0, theme.card_border);
                    canvas.icon(
                        [gx + 10.0, gy + (viz_h - 16.0) * 0.5, 16.0, 16.0],
                        15.0,
                        icons::ui::GAMEPAD,
                        safe_ink(theme.palette.text_muted, rec_bg, &theme.palette),
                    );
                    draw_fitted_face(
                        canvas,
                        [gx + 32.0, gy + 4.0, (gw - 42.0).max(20.0), viz_h - 8.0],
                        10.5,
                        Face::Regular,
                        safe_ink(theme.palette.text_secondary, rec_bg, &theme.palette),
                        TextAlign::Left,
                        "Press any button on a connected controller",
                    );
                }
            }

            y += gp_card_h + gap;
        }
    }

    // 3. SHARING LINKS (when `r.sharing`).
    if ctx.flags.sharing {
        let mut share_items = Vec::with_capacity(4);
        if ctx.flags.enable_shared {
            share_items.push(ActionItem {
                id: "share:copy:shared".to_owned(),
                label: "Shared".to_owned(),
                role: ElementRole::Button,
                active: false,
                danger: false,
                emerald: false,
                icon: Some(icons::ui::SHARE),
            });
        }
        if ctx.flags.enable_player2 {
            share_items.push(ActionItem {
                id: "share:copy:player2".to_owned(),
                label: "Player 2".to_owned(),
                role: ElementRole::Button,
                active: false,
                danger: false,
                emerald: false,
                icon: None,
            });
        }
        if ctx.flags.enable_player3 {
            share_items.push(ActionItem {
                id: "share:copy:player3".to_owned(),
                label: "Player 3".to_owned(),
                role: ElementRole::Button,
                active: false,
                danger: false,
                emerald: false,
                icon: None,
            });
        }
        if ctx.flags.enable_player4 {
            share_items.push(ActionItem {
                id: "share:copy:player4".to_owned(),
                label: "Player 4".to_owned(),
                role: ElementRole::Button,
                active: false,
                danger: false,
                emerald: false,
                icon: None,
            });
        }
        if !share_items.is_empty() {
            let sh_card_h = if compact {
                chip_h
            } else {
                card_pad * 2.0 + 14.0 + 5.0 + chip_h
            };
            if y + sh_card_h <= max_y + 0.5 {
                let sh_bg = if compact {
                    parent_bg
                } else {
                    draw_section_card(canvas, theme, [x, y, w, sh_card_h]);
                    theme.card_opaque()
                };
                let sx = if compact { x } else { x + card_pad };
                let sw = if compact {
                    w
                } else {
                    (w - card_pad * 2.0).max(0.0)
                };
                let sy = if compact {
                    y
                } else {
                    ui_kit::section_kicker(
                        canvas,
                        [sx, y + card_pad, sw, 14.0],
                        "SHARING LINKS",
                        Some(("Copy Invite", theme.palette.text_muted)),
                        safe_ink(theme.palette.text_secondary, sh_bg, &theme.palette),
                    );
                    y + card_pad + 19.0
                };
                draw_action_row(canvas, ctx, sh_bg, [sx, sy, sw, chip_h], &share_items, 9.5);
                y += sh_card_h + gap;
            }
        }
    }

    // 4. VIEWER GRANTS P1-P4 (when connected viewers exist and vertical space remains).
    if !state.viewer_grants.is_empty() && y + row_h <= max_y + 0.5 {
        draw_viewer_grants_p1_p4(canvas, ctx, parent_bg, [x, y, w, chip_h], max_y, font_size);
    }
}

/// Renders Tab 4 (`Telemetry`): Diagnostics launcher (`modal:diagnostics`), live `area_sparkline`,
/// host GPU/CPU/MEM bars, real `stream_info` pipeline rows, 5-stage `stacked_waterfall_bar`, and
/// dynamic 12 WebSockets / 16 WebRTC telemetry tiles.
fn draw_telemetry_tab(canvas: &mut Canvas, ctx: &PulseCtx<'_>, parent_bg: Color, rect: [f32; 4]) {
    let state = ctx.state;
    let theme = &ctx.theme;
    if rect[2] < 80.0 || rect[3] < 48.0 {
        return;
    }

    let card_bg = theme.card_opaque();
    let tile_bg = theme.btn_fill.blend_over(parent_bg);
    let mut y = rect[1];
    let max_y = rect[1] + rect[3];
    let (gpu, cpu, mem) = live_resource_pcts(state);

    // Top interactive Diagnostics bar (`modal:diagnostics`) so Tab 4 is 100% interactive.
    let diag_h = if ctx.metrics.touch {
        TOUCH_MIN_PX
    } else {
        30.0
    };
    if y + diag_h <= max_y + 0.5 {
        draw_pill_button(
            canvas,
            ctx,
            parent_bg,
            [rect[0], y, rect[2], diag_h],
            "modal:diagnostics",
            "Export Session Diagnostics",
            PillStyle {
                role: ElementRole::Button,
                focused: ctx.focused_id == Some("modal:diagnostics"),
                active: false,
                danger: false,
                emerald: false,
                icon: Some(icons::ui::TERMINAL),
                font_size: 10.5,
            },
        );
        y += diag_h + 7.0;
    }

    // Live FPS area_sparkline + host resource utilization bars.
    let top_h = if max_y - y >= 260.0 {
        84.0
    } else {
        safe_clamp((max_y - y) * 0.42, 48.0, 72.0)
    };
    if y + top_h <= max_y + 0.5 {
        if rect[2] >= 320.0 {
            let gap = 8.0;
            let spark_w = ((rect[2] - gap) * 0.58).floor();
            let res_w = (rect[2] - gap - spark_w).max(0.0);
            draw_spark_box(canvas, state, theme, card_bg, [rect[0], y, spark_w, top_h]);

            let res_rect = [rect[0] + spark_w + gap, y, res_w, top_h];
            draw_section_card(canvas, theme, res_rect);
            draw_resource_bars(
                canvas,
                theme,
                card_bg,
                [
                    res_rect[0] + 8.0,
                    res_rect[1] + 8.0,
                    res_rect[2] - 16.0,
                    res_rect[3] - 16.0,
                ],
                gpu,
                cpu,
                mem,
            );
            canvas.tag_element(
                "selkies_resource_bars",
                ElementRole::Chart,
                "Host Resource Utilization",
                res_rect,
                false,
                false,
                Some(theme.palette.text_primary),
                Some(card_bg),
            );
        } else {
            draw_spark_box(canvas, state, theme, card_bg, [rect[0], y, rect[2], top_h]);
        }
        y += top_h + 7.0;
    }

    // Real `stream_info` pipeline readout card (backend, capture, zero-copy, encode, decode, GPU).
    let pipe_h = 54.0;
    if y + pipe_h <= max_y + 0.5 && (max_y - y) >= 92.0 {
        let pipe_rect = [rect[0], y, rect[2], pipe_h];
        draw_section_card(canvas, theme, pipe_rect);
        let si = &state.stream_info;
        let backend = if si.backend.is_empty() {
            "wayland/x11"
        } else {
            si.backend.as_str()
        };
        let capture = if si.capture.is_empty() {
            "capture"
        } else {
            si.capture.as_str()
        };
        let enc_resolved = state.settings.resolve("encoder", &ctx.cond);
        let enc = if si.encoder_name.is_empty() {
            enc_resolved.value.as_str().unwrap_or("h264enc")
        } else {
            si.encoder_name.as_str()
        };
        let dec = if si.decoder_name.is_empty() {
            "client decode"
        } else {
            si.decoder_name.as_str()
        };
        let zc_tag = if si.zero_copy {
            "ZERO-COPY"
        } else if si.hardware_encode {
            "HW ENCODE"
        } else {
            transport_label(state.snapshot.transport)
        };
        ui_kit::section_kicker(
            canvas,
            [rect[0] + 8.0, y + 5.0, rect[2] - 16.0, 13.0],
            "LIVE STREAM PIPELINE",
            Some((zc_tag, theme.emerald())),
            safe_ink(theme.palette.text_secondary, card_bg, &theme.palette),
        );

        let line1 = format!(
            "{backend} ({capture}) -> {enc}{} -> {dec}{}",
            if si.hardware_encode { " [HW]" } else { "" },
            if si.hardware_decode { " [HW]" } else { "" }
        );
        draw_fitted_face(
            canvas,
            [rect[0] + 8.0, y + 20.0, rect[2] - 16.0, 14.0],
            10.0,
            Face::MonoBold,
            safe_ink(theme.palette.text_primary, card_bg, &theme.palette),
            TextAlign::Left,
            &line1,
        );

        let res_str = if !si.resolution_label.is_empty() {
            si.resolution_label.clone()
        } else {
            format!(
                "{}x{} @ {:.0} Hz",
                state.snapshot.telemetry.width.max(1280),
                state.snapshot.telemetry.height.max(720),
                live_fps(state)
            )
        };
        let line2 = if si.gpu_name.is_empty() {
            res_str
        } else {
            format!("{} · {res_str}", si.gpu_name)
        };
        draw_fitted_face(
            canvas,
            [rect[0] + 8.0, y + 36.0, rect[2] - 16.0, 13.0],
            9.5,
            Face::Mono,
            safe_ink(theme.palette.text_muted, card_bg, &theme.palette),
            TextAlign::Left,
            &line2,
        );
        y += pipe_h + 7.0;
    }

    // Pipeline latency waterfall strip.
    let wf_h = 34.0;
    if y + wf_h + 44.0 <= max_y {
        let wf_card = [rect[0], y, rect[2], wf_h];
        draw_section_card(canvas, theme, wf_card);
        let stages = state.telemetry.pipeline_waterfall();
        let total_ms: f32 = stages.iter().map(|s| s.duration_ms).sum();
        let tag = format!("{total_ms:.1} ms total");
        ui_kit::section_kicker(
            canvas,
            [rect[0] + 8.0, y + 4.0, rect[2] - 16.0, 12.0],
            "PIPELINE WATERFALL",
            Some((&tag, theme.cyan())),
            safe_ink(theme.palette.text_secondary, card_bg, &theme.palette),
        );
        ui_kit::stacked_waterfall_bar(
            canvas,
            [rect[0] + 8.0, y + 19.0, rect[2] - 16.0, 9.0],
            &[
                (stages[0].duration_ms, theme.cyan()),
                (stages[1].duration_ms, theme.magenta()),
                (stages[2].duration_ms, theme.violet),
                (stages[3].duration_ms, theme.palette.warning),
                (stages[4].duration_ms, theme.emerald()),
            ],
            4.5,
        );
        y += wf_h + 7.0;
    }

    // Dynamic 12 WebSockets / 16 WebRTC telemetry tiles.
    let rem_h = (max_y - y).max(0.0);
    if rem_h < 32.0 {
        return;
    }
    let tiles = state
        .telemetry
        .tiles_for_transport(state.snapshot.transport);
    let cols: usize = if rect[2] >= 420.0 {
        4
    } else if rect[2] >= 250.0 {
        3
    } else {
        2
    };
    let tile_gap = 6.0;
    let tile_w = ((rect[2] - tile_gap * ((cols - 1) as f32)) / (cols as f32))
        .floor()
        .max(1.0);
    let rows = tiles.len().div_ceil(cols).max(1);
    let tall_grid = (rows as f32) * 40.0 + ((rows.saturating_sub(1)) as f32) * tile_gap;
    let tile_h = if tall_grid <= rem_h + 0.5 { 40.0 } else { 32.0 };

    for (idx, tile) in tiles.iter().enumerate() {
        let col = idx % cols;
        let row = idx / cols;
        let tx = rect[0] + (col as f32) * (tile_w + tile_gap);
        let ty = y + (row as f32) * (tile_h + tile_gap);
        if ty + tile_h > max_y + 0.5 {
            break;
        }
        draw_telemetry_tile(canvas, theme, tile_bg, [tx, ty, tile_w, tile_h], tile);
    }
}

/// Renders the bottom adaptive `PromptFont` input legend bar with real console gamepad and
/// keyboard keycap glyphs (including `Guide / LB+RB+Start` and `B Close`) and a right-aligned
/// input mode pill.
fn draw_prompt_footer(canvas: &mut Canvas, ctx: &PulseCtx<'_>, rect: [f32; 4]) {
    if rect[2] < 40.0 || rect[3] < 14.0 {
        return;
    }
    let theme = &ctx.theme;
    canvas.begin_region(RegionKind::Osd, "Input Legend", rect);
    let bg_opaque = theme.panel_opaque();

    ui_kit::glass_panel(
        canvas,
        rect,
        10.0,
        theme.panel_top,
        theme.panel_bot,
        theme.card_border,
        theme.specular_alpha,
        if ctx.is_gpu {
            theme.shadow
        } else {
            Color::TRANSPARENT
        },
    );

    let pad_x = 10.0;
    let mut right_limit = rect[0] + rect[2] - pad_x;

    // Right live input mode pill on wider viewports.
    if rect[2] >= 620.0 && rect[3] >= 22.0 {
        let mode_lbl = if ctx.metrics.touch {
            "Touch"
        } else {
            "Gamepad / KB"
        };
        let pill_w = safe_clamp(
            canvas.measure_text_face(Face::MonoBold, 11.0, mode_lbl).0 + 22.0,
            76.0,
            134.0,
        );
        let pill_h = safe_clamp(rect[3] - 8.0, 14.0_f32.min(rect[3]), 22.0);
        let pill_x = right_limit - pill_w;
        let pill_y = rect[1] + (rect[3] - pill_h) * 0.5;
        let pill_bg = theme.cyan().with_alpha(32).blend_over(bg_opaque);
        ui_kit::badge_pill(
            canvas,
            [pill_x, pill_y, pill_w, pill_h],
            mode_lbl,
            safe_ink(theme.cyan(), pill_bg, &theme.palette),
            theme.cyan().with_alpha(32),
            theme.cyan().with_alpha(130),
        );
        let mode_tag_w = 72.0;
        draw_fitted_face(
            canvas,
            [
                pill_x - mode_tag_w - 6.0,
                rect[1] + 2.0,
                mode_tag_w,
                (rect[3] - 4.0).max(0.0),
            ],
            10.0,
            Face::Regular,
            safe_ink(theme.palette.text_muted, bg_opaque, &theme.palette),
            TextAlign::Right,
            "Input Mode:",
        );
        right_limit = pill_x - mode_tag_w - 14.0;
    }

    // Left PromptFont keycap glyphs + concise action labels including `Guide / LB+RB+Start`.
    let items: &[(&str, Color, &str)] = if rect[2] >= 920.0 {
        &[
            (icons::prompt::DPAD, theme.cyan(), "Navigate"),
            (icons::prompt::A, theme.emerald(), "Activate"),
            (icons::prompt::LB, theme.cyan(), "Prev"),
            (icons::prompt::RB, theme.cyan(), "Next"),
            (icons::prompt::KEY_TAB, theme.violet_hi, "Wing"),
            (icons::prompt::HOME, theme.pink_hi, "Guide / LB+RB+Start"),
            (icons::prompt::B, theme.palette.danger, "Close"),
        ]
    } else if rect[2] >= 680.0 {
        &[
            (icons::prompt::DPAD, theme.cyan(), "Move"),
            (icons::prompt::A, theme.emerald(), "Select"),
            (icons::prompt::LB, theme.cyan(), "Tab"),
            (icons::prompt::HOME, theme.pink_hi, "Guide / LB+RB+Start"),
            (icons::prompt::B, theme.palette.danger, "Close"),
        ]
    } else if rect[2] >= 440.0 {
        &[
            (icons::prompt::DPAD, theme.cyan(), "Move"),
            (icons::prompt::A, theme.emerald(), "OK"),
            (icons::prompt::HOME, theme.pink_hi, "Guide / LB+RB+Start"),
            (icons::prompt::B, theme.palette.danger, "Close"),
        ]
    } else {
        &[
            (icons::prompt::DPAD, theme.cyan(), "Move"),
            (icons::prompt::A, theme.emerald(), "OK"),
            (icons::prompt::HOME, theme.pink_hi, "Guide"),
            (icons::prompt::B, theme.palette.danger, "Close"),
        ]
    };

    let mut cx = rect[0] + pad_x;
    let cap_h = safe_clamp(rect[3] - 6.0, 12.0_f32.min(rect[3]), 22.0);
    let cap_w = safe_clamp(cap_h + 4.0, 16.0_f32.min(rect[2]), 26.0);
    let cap_y = rect[1] + (rect[3] - cap_h) * 0.5;
    let label_sz = safe_clamp(rect[3] * 0.42, 8.5, 11.0);
    let label_ink = safe_ink(theme.palette.text_secondary, bg_opaque, &theme.palette);

    for &(glyph, accent, text) in items {
        let text_w = canvas
            .measure_text_face(Face::Regular, label_sz, text)
            .0
            .ceil()
            + 4.0;
        let needed = cap_w + 5.0 + text_w + 10.0;
        if cx + needed > right_limit + 4.0 {
            break;
        }
        let cap_rect = [cx, cap_y, cap_w, cap_h];
        let cap_bg = accent.with_alpha(32).blend_over(bg_opaque);
        canvas.rounded_rect(cap_rect, 5.0, accent.with_alpha(32));
        canvas.outline(cap_rect, 5.0, 1.0, accent.with_alpha(130));
        canvas.prompt_glyph(
            cap_rect,
            safe_clamp(cap_h * 0.72, 10.0, 15.0),
            glyph,
            safe_ink(accent, cap_bg, &theme.palette),
        );

        let lx = cx + cap_w + 5.0;
        let lw = (right_limit - lx).min(text_w).max(0.0);
        draw_fitted_face(
            canvas,
            [lx, rect[1] + 2.0, lw, (rect[3] - 4.0).max(0.0)],
            label_sz,
            Face::Regular,
            label_ink,
            TextAlign::Left,
            text,
        );
        cx += needed;
    }

    canvas.tag_element(
        "selkies_input_legend",
        ElementRole::Label,
        "D-Pad Navigate  A Activate  LB/RB Tabs  Guide / LB+RB+Start OSD  B Close",
        rect,
        false,
        false,
        Some(label_ink),
        Some(bg_opaque),
    );
    canvas.end_region();
}

/// Renders the compact Audio Volume card when no MPRIS player is active.
fn draw_volume_only_card(canvas: &mut Canvas, ctx: &PulseCtx<'_>, rect: [f32; 4], vol_h: f32) {
    let theme = &ctx.theme;
    draw_section_card(canvas, theme, rect);
    let card_bg = theme.card_opaque();
    let pad = 8.0;
    let x = rect[0] + pad;
    let y = rect[1] + pad;
    let w = (rect[2] - pad * 2.0).max(0.0);

    let frac = widgets::slider_fraction_for_setting("audio_volume", ctx.state);
    let pct_str = format!("{:.0}%", (frac * 100.0).round());
    ui_kit::section_kicker(
        canvas,
        [x, y, w, 14.0],
        "STREAM AUDIO",
        Some((&pct_str, theme.cyan())),
        safe_ink(theme.palette.text_secondary, card_bg, &theme.palette),
    );
    draw_volume_slider_strip(
        canvas,
        ctx,
        card_bg,
        [x, y + 19.0, w, vol_h],
        frac,
        &pct_str,
    );
}

/// Renders the Audio Volume + live MPRIS Now-Playing card when `r.media && media_player.is_some()`.
fn draw_audio_and_mpris_card(
    canvas: &mut Canvas,
    ctx: &PulseCtx<'_>,
    rect: [f32; 4],
    vol_h: f32,
    btn_h: f32,
    media: &MediaPlayerInfo,
    show_seek: bool,
) {
    let theme = &ctx.theme;
    draw_section_card(canvas, theme, rect);
    let card_bg = theme.card_opaque();
    let pad = 8.0;
    let x = rect[0] + pad;
    let mut y = rect[1] + pad;
    let w = (rect[2] - pad * 2.0).max(0.0);

    let frac = widgets::slider_fraction_for_setting("audio_volume", ctx.state);
    let pct_str = format!("{:.0}%", (frac * 100.0).round());
    ui_kit::section_kicker(
        canvas,
        [x, y, w, 14.0],
        "AUDIO & NOW PLAYING",
        Some((&pct_str, theme.cyan())),
        safe_ink(theme.palette.text_secondary, card_bg, &theme.palette),
    );
    y += 19.0;

    draw_volume_slider_strip(canvas, ctx, card_bg, [x, y, w, vol_h], frac, &pct_str);
    y += vol_h + 6.0;

    // Live track title and artist from `state.media_player`.
    let title = if media.title.trim().is_empty() {
        "Media Session"
    } else {
        media.title.trim()
    };
    let meta = if !media.artist.trim().is_empty() && media.length_secs > 0.0 {
        format!(
            "{} · {} / {}",
            media.artist.trim(),
            format_secs(media.position_secs),
            format_secs(media.length_secs)
        )
    } else if !media.artist.trim().is_empty() {
        media.artist.trim().to_owned()
    } else if media.length_secs > 0.0 {
        format!(
            "{} / {}",
            format_secs(media.position_secs),
            format_secs(media.length_secs)
        )
    } else {
        media.state.to_uppercase()
    };

    let line_str = format!("{title}  -  {meta}");
    draw_fitted_face(
        canvas,
        [x, y, w, 16.0],
        10.5,
        Face::Bold,
        safe_ink(theme.palette.text_primary, card_bg, &theme.palette),
        TextAlign::Left,
        &line_str,
    );
    y += 20.0;

    // Real MPRIS transport buttons: `media:previous`, `media:pause`/`media:play`, `media:next`.
    let playing = media.state.eq_ignore_ascii_case("playing");
    let play_id = if playing { "media:pause" } else { "media:play" };
    let play_label = if playing { "Pause" } else { "Play" };
    let play_icon = if playing {
        icons::ui::PAUSE
    } else {
        icons::ui::PLAY
    };
    let transport_items = [
        ActionItem {
            id: "media:previous".to_owned(),
            label: "Prev".to_owned(),
            role: ElementRole::Button,
            active: false,
            danger: false,
            emerald: false,
            icon: Some(icons::ui::SKIP_BACK),
        },
        ActionItem {
            id: play_id.to_owned(),
            label: play_label.to_owned(),
            role: ElementRole::Button,
            active: playing,
            danger: false,
            emerald: false,
            icon: Some(play_icon),
        },
        ActionItem {
            id: "media:next".to_owned(),
            label: "Next".to_owned(),
            role: ElementRole::Button,
            active: false,
            danger: false,
            emerald: false,
            icon: Some(icons::ui::SKIP_FWD),
        },
    ];
    draw_action_row(
        canvas,
        ctx,
        card_bg,
        [x, y, w, btn_h],
        &transport_items,
        9.5,
    );
    y += btn_h + 4.0;

    // Optional live MPRIS progress bar (`slider:media_seek`).
    if show_seek && y + 16.0 <= rect[1] + rect[3] - 4.0 {
        let seek_frac = widgets::slider_fraction_for_setting("media_seek", ctx.state);
        let seek_rect = [x, y, w, 16.0];
        let focused = ctx.focused_id == Some("slider:media_seek");
        ui_kit::slider_bar(
            canvas,
            seek_rect,
            seek_frac,
            theme.magenta(),
            theme.violet,
            theme.palette.surface_3,
            Color::WHITE,
            focused,
        );
        canvas.tag_element(
            "slider:media_seek",
            ElementRole::Slider,
            "Seek Track",
            seek_rect,
            focused,
            true,
            Some(safe_ink(
                theme.palette.text_primary,
                card_bg,
                &theme.palette,
            )),
            Some(card_bg),
        );
    }
}

/// Renders the draggable `control:audio.volume` slider strip inside the Audio card.
fn draw_volume_slider_strip(
    canvas: &mut Canvas,
    ctx: &PulseCtx<'_>,
    card_bg: Color,
    rect: [f32; 4],
    frac: f32,
    pct_label: &str,
) {
    let theme = &ctx.theme;
    let id = "control:audio.volume";
    let focused = ctx.focused_id == Some(id);
    let hover = ctx.hover_t(id);
    let base_bg = theme.btn_fill.blend_over(card_bg);
    let fill = if focused {
        theme.palette.accent_soft.blend_over(base_bg)
    } else if hover > 0.05 {
        ui_kit::lerp_color(base_bg, theme.palette.surface_3, hover * 0.5)
    } else {
        base_bg
    };

    if ctx.is_gpu && focused {
        canvas.focus_glow(rect, 8.0, 8.0, theme.cyan().with_alpha(145));
    }
    canvas.rounded_rect(rect, 8.0, fill);
    canvas.outline(
        rect,
        8.0,
        if focused { 2.0 } else { 1.0 },
        if focused {
            theme.cyan()
        } else {
            theme.card_border
        },
    );

    let icon_w = 24.0;
    canvas.icon(
        [rect[0] + 6.0, rect[1], icon_w, rect[3]],
        14.0,
        icons::ui::SPEAKER,
        safe_ink(theme.palette.text_secondary, fill, &theme.palette),
    );
    let bar_x = rect[0] + icon_w + 10.0;
    let bar_w = (rect[2] - icon_w - 20.0).max(24.0);
    let bar_h = 16.0_f32.min((rect[3] - 6.0).max(8.0));
    let bar_y = rect[1] + (rect[3] - bar_h) * 0.5;
    ui_kit::slider_bar(
        canvas,
        [bar_x, bar_y, bar_w, bar_h],
        frac,
        theme.magenta(),
        theme.pink_hi,
        theme.palette.surface_3,
        Color::WHITE,
        focused,
    );

    let lbl = format!("Volume {pct_label}");
    canvas.tag_element(
        id,
        ElementRole::Slider,
        &lbl,
        rect,
        focused,
        true,
        Some(safe_ink(theme.palette.text_primary, fill, &theme.palette)),
        Some(fill),
    );
}

/// Draws the Display Topology / Multi-Monitor status card in the Left Quick Session Rail.
fn draw_display_topology_card(canvas: &mut Canvas, ctx: &PulseCtx<'_>, rect: [f32; 4]) {
    let state = ctx.state;
    let theme = &ctx.theme;
    draw_section_card(canvas, theme, rect);
    let card_bg = theme.card_opaque();
    let pad = 8.0;
    let x = rect[0] + pad;
    let y = rect[1] + pad;
    let w = (rect[2] - pad * 2.0).max(0.0);

    let tag = if ctx.flags.is_secondary_display {
        "Secondary"
    } else if ctx.flags.second_screen {
        "Multi-Mon Ready"
    } else {
        "1 Active"
    };
    ui_kit::section_kicker(
        canvas,
        [x, y, w, 14.0],
        "DISPLAY TOPOLOGY",
        Some((tag, theme.palette.text_muted)),
        safe_ink(theme.palette.text_secondary, card_bg, &theme.palette),
    );

    let stage_y = y + 18.0;
    let stage_h = (rect[1] + rect[3] - stage_y - pad).max(18.0);
    let stage_rect = [x, stage_y, w, stage_h];
    canvas.rounded_rect(stage_rect, 7.0, theme.recess_fill);
    canvas.outline(stage_rect, 7.0, 1.0, theme.card_border);

    let mon_max_w = (w - 12.0).max(20.0);
    let mon_w = safe_clamp(w * 0.68, 132.0_f32.min(mon_max_w), 224.0_f32.min(mon_max_w));
    let mon_max_h = (stage_h - 6.0).max(12.0);
    let mon_h = safe_clamp(
        stage_h - 8.0,
        18.0_f32.min(mon_max_h),
        34.0_f32.min(mon_max_h),
    );
    let mon_x = stage_rect[0] + (stage_rect[2] - mon_w) * 0.5;
    let mon_y = stage_rect[1] + (stage_rect[3] - mon_h) * 0.5;
    let mon_rect = [mon_x, mon_y, mon_w, mon_h];
    let mon_tint = theme.cyan().with_alpha(28);
    let mon_bg = mon_tint.blend_over(theme.recess_fill.blend_over(card_bg));
    if ctx.is_gpu {
        canvas.focus_glow(mon_rect, 6.0, 5.0, theme.cyan().with_alpha(80));
    }
    canvas.rounded_rect(mon_rect, 6.0, mon_tint);
    canvas.outline(mon_rect, 6.0, 1.0, theme.cyan());

    let disp_prefix = if ctx.flags.is_secondary_display {
        "D2"
    } else {
        "D1"
    };
    let res_lbl = if !state.stream_info.resolution_label.is_empty() {
        format!("{disp_prefix} · {}", state.stream_info.resolution_label)
    } else {
        format!(
            "{disp_prefix} · {}x{} @ {:.0}Hz",
            state.snapshot.telemetry.width.max(1280),
            state.snapshot.telemetry.height.max(720),
            live_fps(state)
        )
    };
    draw_fitted_face(
        canvas,
        [
            mon_x + 6.0,
            mon_y + 1.0,
            (mon_w - 12.0).max(0.0),
            mon_h - 2.0,
        ],
        9.5,
        Face::MonoBold,
        safe_ink(theme.cyan(), mon_bg, &theme.palette),
        TextAlign::Center,
        &res_lbl,
    );
}

/// Draws a recessed inner PULSE section card container.
fn draw_section_card(canvas: &mut Canvas, theme: &PulseTheme, rect: [f32; 4]) {
    canvas.rounded_rect(rect, 10.0, theme.card_fill);
    canvas.outline(rect, 10.0, 1.0, theme.card_border);
}

/// Returns `true` when the file manager is enabled with upload or download access.
const fn files_accessible(r: RenderableFlags) -> bool {
    r.files && (r.file_upload || r.file_download)
}

/// Returns `true` when either `Apps` or `Files` primary workspace card is permitted.
const fn has_primary_workspace_cards(r: RenderableFlags) -> bool {
    r.apps || files_accessible(r)
}

/// Renders prominent 2-column (or full-width single) primary workspace action cards for `Apps`
/// (`apps:open`) and `Files` (`files:open`) directly under `LIVE PIPELINES` in PULSE's Left Quick
/// Session Rail.
fn draw_workspace_primary_cards(
    canvas: &mut Canvas,
    ctx: &PulseCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
) {
    let show_apps = ctx.flags.apps;
    let show_files = files_accessible(ctx.flags);
    if (!show_apps && !show_files) || rect[2] < 48.0 || rect[3] < 36.0 {
        return;
    }

    let mut cards: Vec<(&'static str, &'static str, &'static str, &'static str, bool)> =
        Vec::with_capacity(2);
    if show_apps {
        cards.push(("apps:open", "Apps", "CATALOG", icons::ui::GRID, true));
    }
    if show_files {
        cards.push(("files:open", "Files", "MANAGER", icons::ui::FOLDER, false));
    }

    let count = cards.len();
    let gap = 7.0;
    let card_w = ((rect[2] - gap * ((count.saturating_sub(1)) as f32)) / (count as f32))
        .floor()
        .max(1.0);
    let theme = &ctx.theme;

    for (idx, (id, title, subtitle, glyph, is_magenta)) in cards.into_iter().enumerate() {
        let cx = rect[0] + (idx as f32) * (card_w + gap);
        let cw = if idx + 1 == count {
            (rect[0] + rect[2] - cx).max(card_w)
        } else {
            card_w
        };
        let crect = [cx, rect[1], cw, rect[3]];
        let radius = 10.0;
        let focused = ctx.focused_id == Some(id);
        let hover = ctx.hover_t(id);

        let accent = if is_magenta {
            theme.magenta()
        } else {
            theme.cyan()
        };
        let accent_hi = if is_magenta {
            theme.pink_hi
        } else {
            theme.cyan()
        };
        let secondary = theme.violet;

        if ctx.is_gpu {
            if focused {
                canvas.focus_glow(crect, radius, 8.0, theme.cyan().with_alpha(155));
            } else if hover > 0.04 {
                let glow_a = safe_clamp((82.0 * hover).round(), 0.0, 255.0) as u8;
                canvas.focus_glow(crect, radius, 6.0, accent.with_alpha(glow_a));
            }
        }

        let base_opaque = theme.card_fill.blend_over(parent_bg);
        let wash_a = if theme.dark {
            safe_clamp((44.0 + 26.0 * hover).round(), 0.0, 255.0) as u8
        } else {
            safe_clamp((26.0 + 18.0 * hover).round(), 0.0, 255.0) as u8
        };
        let sec_a = if theme.dark {
            safe_clamp((26.0 + 18.0 * hover).round(), 0.0, 255.0) as u8
        } else {
            safe_clamp((16.0 + 12.0 * hover).round(), 0.0, 255.0) as u8
        };
        canvas.rounded_rect(crect, radius, theme.card_fill);
        let top_wash = accent.with_alpha(wash_a);
        let bot_wash = secondary.with_alpha(sec_a);
        canvas.grad_v(crect, radius, top_wash, bot_wash);
        let fill_opaque = top_wash.lerp(bot_wash, 0.5).blend_over(base_opaque);

        // Crisp 2px kinetic top accent bar.
        if cw > 18.0 {
            canvas.grad_h(
                [cx + 8.0, rect[1] + 1.0, (cw - 16.0).max(0.0), 2.0],
                1.0,
                accent,
                accent_hi,
            );
        }

        let border = if focused {
            theme.cyan()
        } else {
            let border_a = safe_clamp(
                (if theme.dark { 158.0 } else { 140.0 } + 72.0 * hover).round(),
                0.0,
                255.0,
            ) as u8;
            accent.with_alpha(border_a)
        };
        canvas.outline(crect, radius, if focused { 1.75 } else { 1.25 }, border);

        let fg = safe_ink(theme.palette.text_primary, fill_opaque, &theme.palette);
        let sub_ink = safe_ink(accent_hi, fill_opaque, &theme.palette);

        let badge_sz = safe_clamp(rect[3] - 20.0, 26.0, 32.0);
        let badge_rect = [
            cx + 9.0,
            rect[1] + (rect[3] - badge_sz) * 0.5 + 1.0,
            badge_sz,
            badge_sz,
        ];
        let badge_fill = accent.with_alpha(if theme.dark { 46 } else { 28 });
        let badge_opaque = badge_fill.blend_over(fill_opaque);
        canvas.rounded_rect(badge_rect, 8.0, badge_fill);
        canvas.outline(
            badge_rect,
            8.0,
            1.0,
            accent.with_alpha(if theme.dark { 130 } else { 105 }),
        );
        let icon_ink = safe_ink(accent_hi, badge_opaque, &theme.palette);
        canvas.icon(badge_rect, 15.5, glyph, icon_ink);

        let tx = badge_rect[0] + badge_sz + 8.0;
        let tw = (cx + cw - tx - 8.0).max(12.0);
        let top_y = rect[1] + (rect[3] - 28.0) * 0.5 + 1.0;
        draw_fitted_face(
            canvas,
            [tx, top_y, tw, 15.0],
            12.0,
            Face::Bold,
            fg,
            TextAlign::Left,
            title,
        );
        draw_fitted_face(
            canvas,
            [tx, top_y + 15.0, tw, 12.0],
            9.0,
            Face::MonoBold,
            sub_ink,
            TextAlign::Left,
            subtitle,
        );

        canvas.tag_element(
            id,
            ElementRole::Button,
            title,
            crect,
            focused,
            true,
            Some(fg),
            Some(fill_opaque),
        );
    }
}

/// Returns `true` when at least one live stream pipeline toggle is enabled by server flags.
const fn has_any_pipeline_toggle(r: &RenderableFlags) -> bool {
    r.video_toggle || r.audio_toggle || r.microphone_toggle || r.webcam_toggle || r.gamepad_toggle
}

/// Collects enabled live stream pipeline tiles strictly gated on `r.*_toggle` and
/// `!r.is_secondary_display`.
fn collect_pipeline_tiles(
    ctx: &PulseCtx<'_>,
) -> Vec<(&'static str, &'static str, &'static str, bool)> {
    if ctx.flags.is_secondary_display {
        return Vec::new();
    }
    let state = ctx.state;
    let mut tiles: Vec<(&'static str, &'static str, &'static str, bool)> = Vec::with_capacity(5);
    if ctx.flags.video_toggle {
        tiles.push((
            "stream:video",
            "Video",
            icons::ui::MONITOR,
            stream_enabled(state, "video_enabled", true, &ctx.cond),
        ));
    }
    if ctx.flags.audio_toggle {
        tiles.push((
            "stream:audio",
            "Audio",
            icons::ui::SPEAKER,
            stream_enabled(state, "audio_enabled", true, &ctx.cond),
        ));
    }
    if ctx.flags.microphone_toggle {
        tiles.push((
            "stream:microphone",
            "Mic",
            icons::ui::MIC,
            stream_enabled(state, "microphone_enabled", false, &ctx.cond),
        ));
    }
    if ctx.flags.webcam_toggle {
        tiles.push((
            "stream:webcam",
            "Cam",
            icons::ui::CAMERA,
            stream_enabled(state, "webcam_enabled", false, &ctx.cond),
        ));
    }
    if ctx.flags.gamepad_toggle {
        tiles.push((
            "stream:gamepad",
            "Pad",
            icons::ui::GAMEPAD,
            stream_enabled(state, "gamepad_enabled", true, &ctx.cond),
        ));
    }
    tiles
}

/// Renders one row of square Phosphor icon+label Live Pipeline tiles strictly gated on
/// `r.*_toggle` and `!r.is_secondary_display`.
fn draw_pipeline_tiles(canvas: &mut Canvas, ctx: &PulseCtx<'_>, parent_bg: Color, rect: [f32; 4]) {
    let tiles = collect_pipeline_tiles(ctx);
    if tiles.is_empty() {
        return;
    }
    let count = tiles.len();
    draw_pipeline_tiles_grid(canvas, ctx, parent_bg, rect, &tiles, count, rect[3]);
}

/// Renders Live Pipeline tiles across one or more evenly balanced rows of up to `max_cols`.
fn draw_pipeline_tiles_grid(
    canvas: &mut Canvas,
    ctx: &PulseCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
    tiles: &[(&'static str, &'static str, &'static str, bool)],
    max_cols: usize,
    row_h: f32,
) {
    if tiles.is_empty() || max_cols == 0 {
        return;
    }
    let theme = &ctx.theme;
    let gap = 5.0_f32;
    let mut y = rect[1];

    for chunk in tiles.chunks(max_cols.max(1)) {
        let count = chunk.len();
        let tile_w = ((rect[2] - gap * ((count.saturating_sub(1)) as f32)) / (count as f32))
            .floor()
            .max(1.0);
        for (idx, &(id, label, icon_glyph, active)) in chunk.iter().enumerate() {
            let tx = rect[0] + (idx as f32) * (tile_w + gap);
            let tw = if idx + 1 == count {
                (rect[0] + rect[2] - tx).max(tile_w)
            } else {
                tile_w
            };
            let trect = [tx, y, tw, row_h];
            let focused = ctx.focused_id == Some(id);
            let hover = ctx.hover_t(id);

            if ctx.is_gpu {
                if focused {
                    canvas.focus_glow(trect, 8.0, 8.0, theme.cyan().with_alpha(150));
                } else if active {
                    let glow_a = safe_clamp((68.0 + 36.0 * hover).round(), 0.0, 255.0) as u8;
                    canvas.focus_glow(trect, 8.0, 5.0, theme.emerald().with_alpha(glow_a));
                } else if hover > 0.05 {
                    let glow_a = safe_clamp((64.0 * hover).round(), 0.0, 255.0) as u8;
                    canvas.focus_glow(trect, 8.0, 5.0, theme.cyan().with_alpha(glow_a));
                }
            }

            let fill_opaque = if active {
                let top = theme.emerald().with_alpha(if theme.dark { 52 } else { 38 });
                let bot = theme.cyan().with_alpha(if theme.dark { 30 } else { 22 });
                canvas.grad_v(trect, 8.0, top, bot);
                top.lerp(bot, 0.5).blend_over(parent_bg)
            } else {
                let base = if hover > 0.05 {
                    ui_kit::lerp_color(theme.btn_fill, theme.palette.surface_3, hover * 0.45)
                } else {
                    theme.btn_fill
                };
                canvas.rounded_rect(trect, 8.0, base);
                base.blend_over(parent_bg)
            };

            let border = if focused {
                theme.cyan()
            } else if active {
                theme.emerald().with_alpha(165)
            } else if hover > 0.2 {
                theme.cyan().with_alpha(120)
            } else {
                theme.card_border
            };
            canvas.outline(trect, 8.0, if focused { 2.0 } else { 1.0 }, border);

            let icon_h = safe_clamp(row_h * 0.48, 12.0_f32.min(row_h), 22.0);
            let icon_y = y + 4.0;
            let icon_col = if active {
                safe_ink(theme.emerald(), fill_opaque, &theme.palette)
            } else {
                safe_ink(theme.palette.text_muted, fill_opaque, &theme.palette)
            };
            canvas.icon(
                [tx, icon_y, tw, icon_h],
                safe_clamp(icon_h * 0.78, 10.0, 17.0),
                icon_glyph,
                icon_col,
            );

            let lbl_y = icon_y + icon_h + 1.0;
            let lbl_h = (y + row_h - lbl_y - 3.0).max(10.0);
            let lbl_col = if active || focused {
                safe_ink(theme.palette.text_primary, fill_opaque, &theme.palette)
            } else {
                safe_ink(theme.palette.text_muted, fill_opaque, &theme.palette)
            };
            draw_fitted_face(
                canvas,
                [tx + 2.0, lbl_y, (tw - 4.0).max(0.0), lbl_h],
                9.5,
                if active { Face::Bold } else { Face::Regular },
                lbl_col,
                TextAlign::Center,
                label,
            );

            canvas.tag_element(
                id,
                ElementRole::Toggle,
                label,
                trect,
                focused,
                true,
                Some(lbl_col),
                Some(fill_opaque),
            );
        }
        y += row_h + GAP;
    }
}

/// Renders the file-driven 1-Click Activity Profiles pill row (`preset:*`).
fn draw_presets_row(
    canvas: &mut Canvas,
    ctx: &PulseCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
    font_size: f32,
) {
    let state = ctx.state;
    let raw_fit = ((rect[2] + GAP) / (TOUCH_MIN_PX + GAP)).floor();
    let max_fit = if raw_fit.is_finite() && raw_fit >= 1.0 {
        (raw_fit as usize).clamp(1, 4)
    } else {
        1
    };
    let count = state.presets.presets.len().min(max_fit);
    if count == 0 {
        return;
    }
    let item_w = ((rect[2] - GAP * (count.saturating_sub(1) as f32)) / (count as f32))
        .floor()
        .max(1.0);
    for (idx, preset) in state.presets.presets.iter().take(count).enumerate() {
        let id = format!("preset:{}", preset.id);
        let px = rect[0] + (idx as f32) * (item_w + GAP);
        let pw = if idx + 1 == count {
            (rect[0] + rect[2] - px).max(item_w)
        } else {
            item_w
        };
        let chip_font = if pw < 92.0 { 9.5 } else { font_size.min(10.5) };
        draw_pill_button(
            canvas,
            ctx,
            parent_bg,
            [px, rect[1], pw, rect[3]],
            &id,
            &preset.label,
            PillStyle {
                role: ElementRole::Chip,
                focused: ctx.focused_id == Some(id.as_str()),
                active: state.active_preset_id.as_deref() == Some(preset.id.as_str()),
                danger: false,
                emerald: false,
                icon: None,
                font_size: chip_font,
            },
        );
    }
}

/// Renders the policy-gated Theme / Style Switcher strip (`shell:*`) ONLY when `can_switch()`.
fn draw_shell_switcher_row(
    canvas: &mut Canvas,
    ctx: &PulseCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
    font_size: f32,
) {
    let state = ctx.state;
    if !state.shell_policy.can_switch() {
        return;
    }
    let policy = state.shell_policy.normalized();
    let count = policy.allowed.len();
    if count == 0 {
        return;
    }
    let item_w = ((rect[2] - GAP * (count.saturating_sub(1) as f32)) / (count as f32))
        .floor()
        .max(1.0);
    for (idx, shell) in policy.allowed.iter().copied().enumerate() {
        let id = format!("shell:{}", shell.as_str());
        let px = rect[0] + (idx as f32) * (item_w + GAP);
        let pw = if idx + 1 == count {
            (rect[0] + rect[2] - px).max(item_w)
        } else {
            item_w
        };
        draw_pill_button(
            canvas,
            ctx,
            parent_bg,
            [px, rect[1], pw, rect[3]],
            &id,
            shell_display_name(shell, pw < 82.0),
            PillStyle {
                role: ElementRole::Chip,
                focused: ctx.focused_id == Some(id.as_str()),
                active: state.active_shell == shell,
                danger: false,
                emerald: false,
                icon: None,
                font_size: font_size.min(10.0),
            },
        );
    }
}

/// Renders up to 4 Viewer Grants P1-P4 rows with glowing emerald `grant_input:*` and
/// `grant_pad:*` toggles.
fn draw_viewer_grants_p1_p4(
    canvas: &mut Canvas,
    ctx: &PulseCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
    max_y: f32,
    font_size: f32,
) {
    let mut y = rect[1];
    let col_w = ((rect[2] - GAP) * 0.5).floor().max(1.0);
    for (idx, entry) in ctx.state.viewer_grants.iter().take(4).enumerate() {
        if y + rect[3] > max_y + 0.5 {
            break;
        }
        let row_slot = (idx as u8) + 1;
        let in_id = format!("grant_input:{}", entry.client_id);
        let pad_id = format!("grant_pad:{}", entry.client_id);
        let in_lbl = format!(
            "P{row_slot} {} IN:{}",
            entry.label,
            if entry.has_input { "ON" } else { "OFF" }
        );
        let pad_lbl = match (entry.has_pad, entry.pad_slot) {
            (true, Some(slot)) => format!("P{row_slot} PAD:P{slot}"),
            (true, None) => format!("P{row_slot} PAD:ON"),
            (false, _) => format!("P{row_slot} PAD:OFF"),
        };

        draw_pill_button(
            canvas,
            ctx,
            parent_bg,
            [rect[0], y, col_w, rect[3]],
            &in_id,
            &in_lbl,
            PillStyle {
                role: ElementRole::Toggle,
                focused: ctx.focused_id == Some(in_id.as_str()),
                active: entry.has_input,
                danger: false,
                emerald: true,
                icon: None,
                font_size: font_size.min(10.0),
            },
        );
        draw_pill_button(
            canvas,
            ctx,
            parent_bg,
            [
                rect[0] + col_w + GAP,
                y,
                (rect[2] - col_w - GAP).max(1.0),
                rect[3],
            ],
            &pad_id,
            &pad_lbl,
            PillStyle {
                role: ElementRole::Toggle,
                focused: ctx.focused_id == Some(pad_id.as_str()),
                active: entry.has_pad,
                danger: false,
                emerald: true,
                icon: None,
                font_size: font_size.min(10.0),
            },
        );
        y += rect[3] + GAP;
    }
}

/// Renders one animated boolean toggle row backed by [`ui_kit::toggle_switch_animated`].
#[expect(
    clippy::too_many_arguments,
    reason = "toggle row helper receives canvas, ctx, parent backing color, bounds, semantic id, motion key, label, value, and font size"
)]
fn draw_toggle_row(
    canvas: &mut Canvas,
    ctx: &PulseCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
    id: &str,
    motion_key: &str,
    label: &str,
    is_on: bool,
    font_size: f32,
) {
    let theme = &ctx.theme;
    let focused = ctx.focused_id == Some(id);
    let hover = ctx.hover_t(id);
    let base_bg = theme.btn_fill.blend_over(parent_bg);
    let fill = if focused {
        theme.palette.accent_soft.blend_over(base_bg)
    } else if hover > 0.05 {
        ui_kit::lerp_color(base_bg, theme.palette.surface_3, hover * 0.45)
    } else {
        base_bg
    };

    if ctx.is_gpu && focused {
        canvas.focus_glow(rect, 8.0, 8.0, theme.cyan().with_alpha(145));
    }
    canvas.rounded_rect(rect, 8.0, fill);
    canvas.outline(
        rect,
        8.0,
        if focused { 2.0 } else { 1.0 },
        if focused {
            theme.cyan()
        } else if hover > 0.2 {
            theme.cyan().with_alpha(110)
        } else {
            theme.card_border
        },
    );

    let fg = safe_ink(theme.palette.text_primary, fill, &theme.palette);
    let sw_w = 40.0_f32.min((rect[2] * 0.35).max(24.0));
    let sw_h = safe_clamp(rect[3] - 6.0, 14.0_f32.min(rect[3]), 22.0);
    let sw_x = rect[0] + rect[2] - sw_w - 10.0;
    let sw_y = rect[1] + (rect[3] - sw_h) * 0.5;
    let label_w = (sw_x - rect[0] - 16.0).max(24.0);
    draw_fitted_face(
        canvas,
        [rect[0] + 10.0, rect[1] + 2.0, label_w, rect[3] - 4.0],
        font_size,
        Face::Regular,
        fg,
        TextAlign::Left,
        label,
    );
    ui_kit::toggle_switch_animated(
        canvas,
        [sw_x, sw_y, sw_w, sw_h],
        ctx.toggle_t(motion_key, is_on),
        theme.magenta(),
        theme.violet,
        theme.recess_fill,
        focused,
        hover > 0.25,
    );

    canvas.tag_element(
        id,
        ElementRole::Toggle,
        label,
        rect,
        focused,
        true,
        Some(fg),
        Some(fill),
    );
}

/// Renders one real draggable slider row (`ElementRole::Slider`) with cyan `Face::MonoBold`
/// readout and glowing `ui_kit::slider_bar`.
#[expect(
    clippy::too_many_arguments,
    reason = "slider row helper receives canvas, ctx, parent backing color, bounds, semantic id, label, formatted readout, fraction, and font size"
)]
fn draw_slider_row(
    canvas: &mut Canvas,
    ctx: &PulseCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
    id: &str,
    label: &str,
    val_str: &str,
    frac: f32,
    font_size: f32,
) {
    let theme = &ctx.theme;
    let focused = ctx.focused_id == Some(id);
    let hover = ctx.hover_t(id);
    let base_bg = theme.btn_fill.blend_over(parent_bg);
    let fill = if focused {
        theme.palette.accent_soft.blend_over(base_bg)
    } else if hover > 0.05 {
        ui_kit::lerp_color(base_bg, theme.palette.surface_3, hover * 0.45)
    } else {
        base_bg
    };

    if ctx.is_gpu && focused {
        canvas.focus_glow(rect, 8.0, 8.0, theme.cyan().with_alpha(145));
    }
    canvas.rounded_rect(rect, 8.0, fill);
    canvas.outline(
        rect,
        8.0,
        if focused { 2.0 } else { 1.0 },
        if focused {
            theme.cyan()
        } else if hover > 0.2 {
            theme.cyan().with_alpha(110)
        } else {
            theme.card_border
        },
    );

    let fg = safe_ink(theme.palette.text_primary, fill, &theme.palette);
    let val_ink = safe_ink(theme.cyan(), fill, &theme.palette);

    let top_h = safe_clamp(rect[3] * 0.44, 12.0_f32.min(rect[3] * 0.5), 18.0);
    let val_w = if rect[2] >= 320.0 { 92.0 } else { 68.0 };
    let label_w = (rect[2] - val_w - 22.0).max(24.0);
    draw_fitted_face(
        canvas,
        [rect[0] + 10.0, rect[1] + 2.0, label_w, top_h],
        font_size.min(10.5),
        Face::Regular,
        fg,
        TextAlign::Left,
        label,
    );
    draw_fitted_face(
        canvas,
        [
            rect[0] + rect[2] - val_w - 10.0,
            rect[1] + 2.0,
            val_w,
            top_h,
        ],
        font_size.min(10.5),
        Face::MonoBold,
        val_ink,
        TextAlign::Right,
        val_str,
    );

    let bar_y = rect[1] + top_h + 2.0;
    let bar_h = safe_clamp(
        rect[1] + rect[3] - bar_y - 2.0,
        10.0_f32.min((rect[3] - top_h).max(4.0)),
        18.0,
    );
    ui_kit::slider_bar(
        canvas,
        [rect[0] + 10.0, bar_y, (rect[2] - 20.0).max(24.0), bar_h],
        frac,
        theme.magenta(),
        theme.pink_hi,
        theme.palette.surface_3,
        Color::WHITE,
        focused,
    );

    canvas.tag_element(
        id,
        ElementRole::Slider,
        label,
        rect,
        focused,
        true,
        Some(fg),
        Some(fill),
    );
}

/// Renders one real dropdown trigger row (`dropdown:open:<key>`) with active value pill and
/// chevron indicator.
#[expect(
    clippy::too_many_arguments,
    reason = "dropdown trigger row binds canvas, ctx, backing bg, rect, action id, label, current value, and font size"
)]
fn draw_dropdown_trigger_row(
    canvas: &mut Canvas,
    ctx: &PulseCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
    id: &str,
    label: &str,
    current_value: &str,
    font_size: f32,
) {
    let theme = &ctx.theme;
    let focused = ctx.focused_id == Some(id);
    let hover = ctx.hover_t(id);
    let base_bg = theme.btn_fill.blend_over(parent_bg);
    let fill = if focused {
        theme.palette.accent_soft.blend_over(base_bg)
    } else if hover > 0.05 {
        ui_kit::lerp_color(base_bg, theme.palette.surface_3, hover * 0.45)
    } else {
        base_bg
    };

    if ctx.is_gpu && focused {
        canvas.focus_glow(rect, 8.0, 8.0, theme.cyan().with_alpha(145));
    }
    canvas.rounded_rect(rect, 8.0, fill);
    canvas.outline(
        rect,
        8.0,
        if focused { 2.0 } else { 1.0 },
        if focused {
            theme.cyan()
        } else if hover > 0.2 {
            theme.cyan().with_alpha(110)
        } else {
            theme.card_border
        },
    );

    let fg = safe_ink(theme.palette.text_primary, fill, &theme.palette);
    let pill_w = (if rect[2] >= 360.0 { 148.0 } else { 104.0_f32 }).min((rect[2] * 0.48).max(48.0));
    let pill_h = safe_clamp(rect[3] - 6.0, 16.0_f32.min(rect[3]), 28.0);
    let pill_x = rect[0] + rect[2] - pill_w - 8.0;
    let pill_y = rect[1] + (rect[3] - pill_h) * 0.5;
    let label_w = (pill_x - rect[0] - 16.0).max(32.0);

    draw_fitted_face(
        canvas,
        [rect[0] + 10.0, rect[1] + 2.0, label_w, rect[3] - 4.0],
        font_size,
        Face::Regular,
        fg,
        TextAlign::Left,
        label,
    );

    let pill_bg = theme.recess_fill.blend_over(fill);
    canvas.rounded_rect([pill_x, pill_y, pill_w, pill_h], 6.0, theme.recess_fill);
    canvas.outline(
        [pill_x, pill_y, pill_w, pill_h],
        6.0,
        1.0,
        theme.card_border,
    );
    draw_fitted_face(
        canvas,
        [
            pill_x + 8.0,
            pill_y + 2.0,
            (pill_w - 26.0).max(0.0),
            pill_h - 4.0,
        ],
        10.0,
        Face::MonoBold,
        safe_ink(theme.palette.text_primary, pill_bg, &theme.palette),
        TextAlign::Left,
        current_value,
    );
    canvas.icon(
        [pill_x + pill_w - 18.0, pill_y, 14.0, pill_h],
        11.0,
        icons::ui::CHEVRON_DOWN,
        safe_ink(theme.palette.text_secondary, pill_bg, &theme.palette),
    );

    canvas.tag_element(
        id,
        ElementRole::Button,
        label,
        rect,
        focused,
        true,
        Some(fg),
        Some(fill),
    );
}

/// Draws the framed FPS `area_sparkline` card inside the Telemetry tab.
fn draw_spark_box(
    canvas: &mut Canvas,
    state: &UiState,
    theme: &PulseTheme,
    card_bg: Color,
    rect: [f32; 4],
) {
    draw_section_card(canvas, theme, rect);

    let title = format!(
        "FPS {:.0}  ·  RTT {:.1} ms",
        live_fps(state),
        live_rtt(state)
    );
    draw_fitted_face(
        canvas,
        [rect[0] + 8.0, rect[1] + 5.0, rect[2] - 16.0, 14.0],
        10.0,
        Face::MonoBold,
        safe_ink(theme.cyan(), card_bg, &theme.palette),
        TextAlign::Left,
        &title,
    );
    let chart_rect = [
        rect[0] + 8.0,
        rect[1] + 22.0,
        (rect[2] - 16.0).max(0.0),
        (rect[3] - 28.0).max(0.0),
    ];
    if chart_rect[2] > 8.0 && chart_rect[3] > 6.0 {
        canvas.rounded_rect(chart_rect, 5.0, theme.recess_fill);
        let inner = [
            chart_rect[0] + 3.0,
            chart_rect[1] + 3.0,
            (chart_rect[2] - 6.0).max(2.0),
            (chart_rect[3] - 6.0).max(2.0),
        ];
        let series = state.telemetry.fps_series();
        let max_val = series.iter().copied().fold(60.0_f32, f32::max).max(60.0);
        if series.is_empty() {
            canvas.area_sparkline(
                inner,
                &[live_fps(state).max(1.0)],
                max_val,
                theme.cyan(),
                theme.cyan().with_alpha(96),
            );
        } else {
            let start = series.len().saturating_sub(60);
            canvas.area_sparkline(
                inner,
                &series[start..],
                max_val,
                theme.cyan(),
                theme.cyan().with_alpha(96),
            );
        }
    }

    canvas.tag_element(
        "selkies_fps_sparkline",
        ElementRole::Chart,
        "FPS Sparkline",
        rect,
        false,
        false,
        Some(safe_ink(theme.cyan(), card_bg, &theme.palette)),
        Some(card_bg),
    );
}

/// Draws emerald/cyan/violet horizontal GPU, CPU, and MEM utilization bars inside `rect`.
fn draw_resource_bars(
    canvas: &mut Canvas,
    theme: &PulseTheme,
    backing_bg: Color,
    rect: [f32; 4],
    gpu: f32,
    cpu: f32,
    mem: f32,
) {
    if rect[2] < 48.0 || rect[3] < 24.0 {
        return;
    }
    let rows = [
        ("GPU", gpu, theme.emerald(), theme.cyan()),
        ("CPU", cpu, theme.cyan(), theme.violet),
        ("MEM", mem, theme.violet, theme.magenta()),
    ];
    let row_gap = 4.0;
    let row_h = ((rect[3] - row_gap * 2.0) / 3.0).floor().max(8.0);
    let lbl_w = 28.0_f32.min(rect[2] * 0.25);
    let pct_w = 34.0_f32.min(rect[2] * 0.28);
    let bar_w = (rect[2] - lbl_w - pct_w - 8.0).max(12.0);
    let font_sz = safe_clamp(row_h - 1.0, 8.0, 10.0);

    for (idx, (name, pct, col_l, col_r)) in rows.iter().enumerate() {
        let ry = rect[1] + (idx as f32) * (row_h + row_gap);
        if ry + row_h > rect[1] + rect[3] + 0.5 {
            break;
        }
        draw_fitted_face(
            canvas,
            [rect[0], ry, lbl_w, row_h],
            font_sz,
            Face::MonoBold,
            safe_ink(theme.palette.text_secondary, backing_bg, &theme.palette),
            TextAlign::Left,
            name,
        );
        let bx = rect[0] + lbl_w + 4.0;
        let bh = safe_clamp(row_h - 4.0, 4.0, 8.0);
        let by = ry + (row_h - bh) * 0.5;
        canvas.rounded_rect([bx, by, bar_w, bh], bh * 0.5, theme.palette.surface_3);
        let frac = safe_clamp(*pct, 0.0, 100.0) / 100.0;
        canvas.grad_h(
            [bx, by, (bar_w * frac).max(4.0), bh],
            bh * 0.5,
            *col_l,
            *col_r,
        );

        let pct_str = format!("{pct:.0}%");
        draw_fitted_face(
            canvas,
            [bx + bar_w + 4.0, ry, pct_w, row_h],
            font_sz,
            Face::MonoBold,
            safe_ink(theme.palette.text_primary, backing_bg, &theme.palette),
            TextAlign::Right,
            &pct_str,
        );
    }
}

/// Draws a single compact telemetry metric tile inside the Telemetry tab.
fn draw_telemetry_tile(
    canvas: &mut Canvas,
    theme: &PulseTheme,
    bg_opaque: Color,
    rect: [f32; 4],
    tile: &TelemetryTile,
) {
    canvas.rounded_rect(rect, 7.0, theme.btn_fill);
    let border = if tile.warn {
        theme.palette.warning
    } else {
        theme.card_border
    };
    canvas.outline(rect, 7.0, 1.0, border);

    let key_label = short_tile_label(tile.key);
    let val_label = if tile.unit.is_empty() {
        tile.value.clone()
    } else {
        format!("{} {}", tile.value, tile.unit)
    };
    let val_color = if tile.warn {
        safe_ink(theme.palette.warning, bg_opaque, &theme.palette)
    } else {
        safe_ink(theme.palette.text_primary, bg_opaque, &theme.palette)
    };

    let pad = 5.0;
    let half_h = ((rect[3] - pad * 2.0) * 0.5).floor().max(8.0);
    draw_fitted_face(
        canvas,
        [rect[0] + pad, rect[1] + pad, rect[2] - pad * 2.0, half_h],
        8.5,
        Face::MonoBold,
        safe_ink(theme.palette.text_muted, bg_opaque, &theme.palette),
        TextAlign::Left,
        key_label,
    );
    draw_fitted_face(
        canvas,
        [
            rect[0] + pad,
            rect[1] + pad + half_h,
            rect[2] - pad * 2.0,
            half_h,
        ],
        10.5,
        Face::MonoBold,
        val_color,
        TextAlign::Left,
        &val_label,
    );

    canvas.tag_element(
        &format!("tile:{}", tile.key),
        ElementRole::Label,
        key_label,
        rect,
        false,
        false,
        Some(val_color),
        Some(bg_opaque),
    );
}

/// Renders one horizontal row of [`ActionItem`] buttons evenly distributed across `rect`.
fn draw_action_row(
    canvas: &mut Canvas,
    ctx: &PulseCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
    items: &[ActionItem],
    font_size: f32,
) {
    let n = items.len();
    if n == 0 || rect[2] <= 0.0 || rect[3] <= 0.0 {
        return;
    }
    let total_gap = GAP * (n.saturating_sub(1) as f32);
    let item_w = ((rect[2] - total_gap) / (n as f32)).floor().max(1.0);
    for (idx, item) in items.iter().enumerate() {
        let bx = rect[0] + (idx as f32) * (item_w + GAP);
        let bw = if idx + 1 == n {
            (rect[0] + rect[2] - bx).max(item_w)
        } else {
            item_w
        };
        draw_pill_button(
            canvas,
            ctx,
            parent_bg,
            [bx, rect[1], bw, rect[3]],
            &item.id,
            &item.label,
            PillStyle {
                role: item.role,
                focused: ctx.focused_id == Some(item.id.as_str()),
                active: item.active,
                danger: item.danger,
                emerald: item.emerald,
                icon: item.icon,
                font_size,
            },
        );
    }
}

/// Renders [`ActionItem`] buttons across one or more evenly balanced rows of up to `max_cols`.
#[expect(
    clippy::too_many_arguments,
    reason = "grid helper receives canvas, ctx, parent backing color, bounds, items, column cap, row height, and font size"
)]
fn draw_action_grid(
    canvas: &mut Canvas,
    ctx: &PulseCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
    items: &[ActionItem],
    max_cols: usize,
    row_h: f32,
    font_size: f32,
) {
    if items.is_empty() || max_cols == 0 {
        return;
    }
    let cols = max_cols.max(1);
    let mut y = rect[1];
    let max_y = rect[1] + rect[3];
    for chunk in items.chunks(cols) {
        if y + row_h > max_y + 0.5 {
            break;
        }
        draw_action_row(
            canvas,
            ctx,
            parent_bg,
            [rect[0], y, rect[2], row_h],
            chunk,
            font_size,
        );
        y += row_h + GAP;
    }
}

/// Draws a kinetic PULSE rounded pill button with optional Phosphor icon, active magenta-violet
/// or emerald gradient tint, animated hover glow, GPU cyan focus halo, and WCAG-safe ink.
fn draw_pill_button(
    canvas: &mut Canvas,
    ctx: &PulseCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
    id: &str,
    label: &str,
    style: PillStyle,
) {
    let theme = &ctx.theme;
    let radius = 8.0;
    let hover = ctx.hover_t(id);
    let base = theme.btn_fill.blend_over(parent_bg);

    let featured_ws = !style.active && !style.danger && matches!(id, "apps:open" | "files:open");
    let ws_accent = if id == "apps:open" {
        theme.magenta()
    } else {
        theme.cyan()
    };

    if ctx.is_gpu {
        if style.focused {
            canvas.focus_glow(rect, radius, 8.0, theme.cyan().with_alpha(150));
        } else if style.active && style.danger {
            canvas.focus_glow(rect, radius, 6.0, theme.palette.danger.with_alpha(105));
        } else if style.active {
            let glow_col = if style.emerald {
                theme.emerald()
            } else {
                theme.magenta()
            };
            let glow_a = safe_clamp((80.0 + 36.0 * hover).round(), 0.0, 255.0) as u8;
            canvas.focus_glow(rect, radius, 5.0, glow_col.with_alpha(glow_a));
        } else if featured_ws && hover > 0.04 {
            let glow_a = safe_clamp((82.0 * hover).round(), 0.0, 255.0) as u8;
            canvas.focus_glow(rect, radius, 5.0, ws_accent.with_alpha(glow_a));
        } else if hover > 0.05 {
            let glow_a = safe_clamp((72.0 * hover).round(), 0.0, 255.0) as u8;
            canvas.focus_glow(rect, radius, 5.0, theme.cyan().with_alpha(glow_a));
        }
    }

    let fill_opaque = if style.danger && style.active {
        let f = theme.palette.danger.with_alpha(68);
        canvas.rounded_rect(rect, radius, f);
        f.blend_over(base)
    } else if style.active && style.emerald {
        let f = theme.emerald().with_alpha(if theme.dark { 58 } else { 42 });
        canvas.rounded_rect(rect, radius, f);
        f.blend_over(base)
    } else if style.active {
        let l = theme.magenta().with_alpha(if theme.dark { 72 } else { 48 });
        let r = theme.violet.with_alpha(if theme.dark { 82 } else { 54 });
        canvas.grad_h(rect, radius, l, r);
        l.lerp(r, 0.5).blend_over(base)
    } else if style.focused {
        let f = theme.palette.surface_3;
        canvas.rounded_rect(rect, radius, f);
        f.blend_over(parent_bg)
    } else if featured_ws {
        let l = ws_accent.with_alpha(if theme.dark { 46 } else { 28 });
        let r = theme.violet.with_alpha(if theme.dark { 34 } else { 20 });
        canvas.rounded_rect(rect, radius, theme.btn_fill);
        canvas.grad_h(rect, radius, l, r);
        l.lerp(r, 0.5).blend_over(base)
    } else {
        let f = if hover > 0.05 {
            ui_kit::lerp_color(theme.btn_fill, theme.palette.surface_3, hover * 0.45)
        } else {
            theme.btn_fill
        };
        canvas.rounded_rect(rect, radius, f);
        f.blend_over(parent_bg)
    };

    let border = if style.focused {
        theme.cyan()
    } else if style.danger && style.active {
        theme.palette.danger
    } else if style.danger {
        theme.palette.danger.with_alpha(120)
    } else if style.active && style.emerald {
        theme.emerald().with_alpha(170)
    } else if style.active {
        theme.magenta()
    } else if featured_ws {
        ws_accent.with_alpha(if theme.dark { 175 } else { 150 })
    } else if hover > 0.2 {
        theme.cyan().with_alpha(120)
    } else {
        theme.card_border
    };
    canvas.outline(
        rect,
        radius,
        if style.focused || style.active || featured_ws {
            1.5
        } else {
            1.0
        },
        border,
    );

    let preferred_fg = if style.danger && !style.active {
        theme.palette.danger
    } else if style.active && style.emerald {
        theme.emerald()
    } else {
        theme.palette.text_primary
    };
    let fg = safe_ink(preferred_fg, fill_opaque, &theme.palette);

    let show_icon = style.icon.filter(|_| rect[2] >= 68.0);
    let text_rect = if let Some(glyph) = show_icon {
        let icon_sz = safe_clamp(rect[3] * 0.42, 10.0_f32.min(rect[3]), 15.0);
        let ix = rect[0] + 7.0;
        let iw = icon_sz + 2.0;
        canvas.icon([ix, rect[1], iw, rect[3]], icon_sz, glyph, fg);
        [
            ix + iw + 3.0,
            rect[1] + 2.0,
            (rect[2] - (iw + 16.0)).max(0.0),
            (rect[3] - 4.0).max(0.0),
        ]
    } else {
        [
            rect[0] + 4.0,
            rect[1] + 2.0,
            (rect[2] - 8.0).max(0.0),
            (rect[3] - 4.0).max(0.0),
        ]
    };

    draw_fitted_face(
        canvas,
        text_rect,
        style.font_size,
        if style.active {
            Face::Bold
        } else {
            Face::Regular
        },
        fg,
        if show_icon.is_some() {
            TextAlign::Left
        } else {
            TextAlign::Center
        },
        label,
    );

    canvas.tag_element(
        id,
        style.role,
        label,
        rect,
        style.focused,
        true,
        Some(fg),
        Some(fill_opaque),
    );
}

/// Builds the direct 3-way Stats Overlay selector items (`set:stats_overlay:0|1|2`).
fn build_stats_overlay_items(state: &UiState) -> [ActionItem; 3] {
    [
        ActionItem {
            id: "set:stats_overlay:0".to_owned(),
            label: "Off".to_owned(),
            role: ElementRole::Chip,
            active: state.stats_overlay.mode == StatsOverlayMode::Off,
            danger: false,
            emerald: false,
            icon: None,
        },
        ActionItem {
            id: "set:stats_overlay:1".to_owned(),
            label: "Strip".to_owned(),
            role: ElementRole::Chip,
            active: state.stats_overlay.mode == StatsOverlayMode::CompactStrip,
            danger: false,
            emerald: false,
            icon: None,
        },
        ActionItem {
            id: "set:stats_overlay:2".to_owned(),
            label: "Full".to_owned(),
            role: ElementRole::Chip,
            active: state.stats_overlay.mode == StatsOverlayMode::FullPanel,
            danger: false,
            emerald: false,
            icon: None,
        },
    ]
}

/// Builds the Display & Capture buttons strictly gated on `state.renderable()` and `capabilities`.
fn build_display_capture_items(ctx: &PulseCtx<'_>, terse: bool) -> Vec<ActionItem> {
    let state = ctx.state;
    let r = ctx.flags;
    let mut items = Vec::with_capacity(6);

    items.push(ActionItem {
        id: "mode:windowed".to_owned(),
        label: if terse { "Win" } else { "Windowed" }.to_owned(),
        role: ElementRole::Chip,
        active: state.snapshot.display_mode == DisplayMode::Windowed,
        danger: false,
        emerald: false,
        icon: None,
    });
    if r.fullscreen {
        items.push(ActionItem {
            id: "mode:fullscreen".to_owned(),
            label: if terse { "Full" } else { "Fullscr" }.to_owned(),
            role: ElementRole::Chip,
            active: state.snapshot.display_mode == DisplayMode::Fullscreen,
            danger: false,
            emerald: false,
            icon: None,
        });
    }
    if r.gaming_mode {
        items.push(ActionItem {
            id: "control:input.gaming_mode".to_owned(),
            label: if terse { "Lock" } else { "Game Lock" }.to_owned(),
            role: ElementRole::Toggle,
            active: state.snapshot.input_ownership == InputOwnership::GamingLock,
            danger: false,
            emerald: true,
            icon: None,
        });
    }
    if !r.is_secondary_display && r.second_screen {
        items.push(ActionItem {
            id: "display2:open_picker".to_owned(),
            label: if terse { "+Disp" } else { "Add Display" }.to_owned(),
            role: ElementRole::Button,
            active: state.screen_placement.open,
            danger: false,
            emerald: false,
            icon: if terse {
                None
            } else {
                Some(icons::ui::MONITOR)
            },
        });
    }
    if r.recording {
        items.push(ActionItem {
            id: "recording:toggle".to_owned(),
            label: if state.recording.active {
                "REC*".to_owned()
            } else {
                "REC".to_owned()
            },
            role: ElementRole::Toggle,
            active: state.recording.active,
            danger: true,
            emerald: false,
            icon: if terse { None } else { Some(icons::ui::RECORD) },
        });
    }
    if state.snapshot.capabilities.supports_seamless {
        items.push(ActionItem {
            id: "mode:seamless".to_owned(),
            label: if terse { "Seam" } else { "Seamless" }.to_owned(),
            role: ElementRole::Chip,
            active: state.snapshot.display_mode == DisplayMode::Seamless,
            danger: false,
            emerald: false,
            icon: None,
        });
    }

    items
}

/// Builds the Quick Tools buttons strictly gated on `state.renderable()` and `capabilities`.
///
/// When `include_workspace` is `false`, `Apps` and `Files` are omitted because they are already
/// promoted as primary workspace action cards directly under `LIVE PIPELINES`.
fn build_quick_tools_items(
    ctx: &PulseCtx<'_>,
    terse: bool,
    include_workspace: bool,
) -> Vec<ActionItem> {
    let r = ctx.flags;
    let caps = ctx.state.snapshot.capabilities;
    let mut items = Vec::with_capacity(8);

    if include_workspace && r.apps {
        items.push(ActionItem {
            id: "apps:open".to_owned(),
            label: "Apps".to_owned(),
            role: ElementRole::Button,
            active: false,
            danger: false,
            emerald: false,
            icon: if terse { None } else { Some(icons::ui::GRID) },
        });
    }
    if include_workspace && files_accessible(r) {
        items.push(ActionItem {
            id: "files:open".to_owned(),
            label: "Files".to_owned(),
            role: ElementRole::Button,
            active: false,
            danger: false,
            emerald: false,
            icon: if terse { None } else { Some(icons::ui::FOLDER) },
        });
    }
    if r.clipboard {
        items.push(ActionItem {
            id: "clipboard:copy_local".to_owned(),
            label: "Clip".to_owned(),
            role: ElementRole::Button,
            active: false,
            danger: false,
            emerald: false,
            icon: if terse {
                None
            } else {
                Some(icons::ui::CLIPBOARD)
            },
        });
    }
    if r.sharing {
        items.push(ActionItem {
            id: "share:copy:shared".to_owned(),
            label: "Share".to_owned(),
            role: ElementRole::Button,
            active: false,
            danger: false,
            emerald: false,
            icon: if terse { None } else { Some(icons::ui::SHARE) },
        });
    }
    if r.pelorus {
        items.push(ActionItem {
            id: "modal:pelorus".to_owned(),
            label: "Pelorus".to_owned(),
            role: ElementRole::Button,
            active: false,
            danger: false,
            emerald: false,
            icon: if terse {
                None
            } else {
                Some(icons::ui::SPARKLE)
            },
        });
    }
    if caps.supports_sealskin_hub {
        items.push(ActionItem {
            id: "hub:open".to_owned(),
            label: "Hub".to_owned(),
            role: ElementRole::Button,
            active: false,
            danger: false,
            emerald: false,
            icon: if terse { None } else { Some(icons::ui::LAYERS) },
        });
        items.push(ActionItem {
            id: "modal:pair".to_owned(),
            label: "Pair".to_owned(),
            role: ElementRole::Button,
            active: false,
            danger: false,
            emerald: false,
            icon: if terse { None } else { Some(icons::ui::QR) },
        });
    }
    items.push(ActionItem {
        id: "disconnect".to_owned(),
        label: if terse { "Disc" } else { "Disconn" }.to_owned(),
        role: ElementRole::Button,
        active: false,
        danger: true,
        emerald: false,
        icon: if terse { None } else { Some(icons::ui::POWER) },
    });

    items
}

/// Fits and draws antialiased TrueType text in `face` strictly inside `rect` so `TextClipped`
/// lints stay at zero across every viewport.
fn draw_fitted_face(
    canvas: &mut Canvas,
    rect: [f32; 4],
    size: f32,
    face: Face,
    color: Color,
    align: TextAlign,
    text: &str,
) {
    if rect[2] < 4.0 || rect[3] < 6.0 || text.is_empty() {
        return;
    }
    let font_size = size.min((rect[3] - 0.5).max(6.0));
    if font_size > rect[3] {
        return;
    }
    let line = text.lines().next().unwrap_or("");
    if line.is_empty() {
        return;
    }
    let max_w = (rect[2] - 0.5).max(0.0);
    let fitted = canvas.fit_text_face(face, font_size, line, max_w);
    if !fitted.is_empty() {
        let _ = canvas.text_clipped_face(rect, font_size, face, color, align, &fitted);
    }
}

/// Returns `preferred` when it clears WCAG UI contrast (`>= 3.5`) over `bg`, otherwise falls back
/// to the highest-contrast text ink.
fn safe_ink(preferred: Color, bg: Color, palette: &ShellPalette) -> Color {
    if preferred.contrast_ratio(bg) >= 3.5 {
        preferred
    } else if palette.text_primary.contrast_ratio(bg) >= 4.5 {
        palette.text_primary
    } else if Color::WHITE.contrast_ratio(bg) >= Color::BLACK.contrast_ratio(bg) {
        Color::WHITE
    } else {
        Color::BLACK
    }
}

/// Reads whether a named media stream toggle is enabled in `state.settings`.
fn stream_enabled(state: &UiState, key: &str, default_on: bool, ctx: &ConditionalContext) -> bool {
    state
        .settings
        .resolve(key, ctx)
        .value
        .as_bool()
        .unwrap_or(default_on)
}

/// Builds a [`ConditionalContext`] from the live [`UiState`].
fn conditional_context(state: &UiState) -> ConditionalContext {
    ConditionalContext {
        manual_resolution: false,
        width: state.snapshot.telemetry.width,
        height: state.snapshot.telemetry.height,
        dpr: 1.0,
        rate_control: "cbr".to_owned(),
        is_macos: false,
        transport: state.snapshot.transport,
    }
}

/// Resolves a human-readable label for a selected audio input/output device.
fn resolve_audio_device_label(
    devices: &[crate::state::AudioDeviceEntry],
    selected_id: &str,
) -> String {
    if selected_id.is_empty() || selected_id.eq_ignore_ascii_case("default") {
        return "System Default".to_owned();
    }
    devices
        .iter()
        .find(|d| d.id == selected_id)
        .map(|d| {
            if d.label.is_empty() {
                d.id.clone()
            } else {
                d.label.clone()
            }
        })
        .unwrap_or_else(|| selected_id.to_owned())
}

/// Formats seconds as `MM:SS` for MPRIS track playback readouts.
fn format_secs(secs: f32) -> String {
    let total = secs.max(0.0).floor() as u32;
    format!("{:02}:{:02}", total / 60, total % 60)
}

/// Returns a readable encoder name for dropdown triggers.
fn encoder_display_name(enc: &str) -> String {
    match enc {
        "h264enc" | "x264enc" => "H.264",
        "h265enc" => "H.265 / HEVC",
        "av1enc" => "AV1",
        "vp9enc" => "VP9",
        "vp8enc" => "VP8",
        "jpeg" => "JPEG Stripes",
        other => other,
    }
    .to_owned()
}

/// Returns a compact chip label for direct-select encoder chips (`set:encoder:*`).
fn encoder_chip_name(enc: &str) -> String {
    match enc {
        "h264enc" | "x264enc" => "H.264",
        "h265enc" => "H.265",
        "av1enc" => "AV1",
        "vp9enc" => "VP9",
        "vp8enc" => "VP8",
        "jpeg" => "JPEG",
        other => other,
    }
    .to_owned()
}

/// Returns a theme display name for the Theme/Style selector (`shell:*`).
const fn shell_display_name(shell: UiShellId, narrow: bool) -> &'static str {
    match shell {
        UiShellId::Tactile => "Tactile",
        UiShellId::Aura => "Aura",
        UiShellId::Vector01 => {
            if narrow {
                "V01"
            } else {
                "VECTOR-01"
            }
        }
        UiShellId::Pulse => "Pulse",
    }
}

/// Returns the display badge label for the active streaming transport.
const fn transport_label(transport: TransportKind) -> &'static str {
    match transport {
        TransportKind::WebSockets => "WS",
        TransportKind::WebRtc => "WEBRTC",
    }
}

/// Returns a concise status label for [`StatsOverlayMode`].
const fn stats_overlay_label(mode: StatsOverlayMode) -> &'static str {
    match mode {
        StatsOverlayMode::Off => "Off",
        StatsOverlayMode::CompactStrip => "Strip",
        StatsOverlayMode::FullPanel => "Full",
    }
}

/// Returns a terse uppercase tile header for a telemetry metric key.
fn short_tile_label(key: &str) -> &'static str {
    match key {
        "encode_ms" => "ENC",
        "pipeline_ms" => "PIPE",
        "send_ms" => "SEND",
        "decode_ms" => "DEC",
        "jitter_buffer_ms" => "JBUF",
        "present_ms" => "PRES",
        "audio_buffer_ms" => "ABUF",
        "video_mbps" => "VID",
        "peak_mbps" => "PEAK",
        "received_mb" => "RX",
        "packet_loss_percent" => "LOSS",
        "frames_dropped" => "DROP",
        "lost_frames" => "LOST",
        "frames_not_shown" => "SKIP",
        "freezes" => "FRZ",
        "nacks" => "NACK",
        "keyframe_requests" => "KEYF",
        _ => "STAT",
    }
}

/// Reads the live FPS figure from telemetry history or snapshot.
fn live_fps(state: &UiState) -> f32 {
    state
        .telemetry
        .latest()
        .map_or(state.snapshot.telemetry.fps, |s| s.fps)
}

/// Reads the live RTT figure in milliseconds from telemetry history or snapshot.
fn live_rtt(state: &UiState) -> f32 {
    state
        .telemetry
        .latest()
        .map_or(state.snapshot.telemetry.rtt_ms, |s| s.rtt_ms)
}

/// Reads host GPU, CPU, and MEM utilization percentages from the latest telemetry sample.
fn live_resource_pcts(state: &UiState) -> (f32, f32, f32) {
    state
        .telemetry
        .latest()
        .map_or((0.0, 0.0, 0.0), |s| (s.gpu_pct, s.cpu_pct, s.mem_pct))
}

#[cfg(test)]
mod tests {
    use std::collections::{HashSet, VecDeque};

    use serde_json::json;

    use super::*;
    use crate::agent::AgentHost;
    use crate::contract::{ClientCapabilities, ConnectionStatus, ShellPolicy};
    use crate::input::{FocusCandidate, NavDir, ViewportPreset, find_next_focus};
    use crate::runtime::{HitResult, SelkiesUi};
    use crate::settings::ServerSettingState;
    use crate::state::{
        AudioDeviceEntry, GamepadSnapshot, MediaPlayerInfo, StreamPipelineInfo, TelemetrySample,
        ViewerGrantEntry,
    };

    fn populated_state() -> UiState {
        let mut state = UiState::new();
        state.active_shell = UiShellId::Pulse;
        state.shell_policy = ShellPolicy::allow_all(UiShellId::Pulse);
        state.snapshot.status = ConnectionStatus::Connected;
        state.snapshot.capabilities = ClientCapabilities::desktop_native();
        state.snapshot.input_ownership = InputOwnership::OsdCaptured;
        state.snapshot.telemetry.width = 1920;
        state.snapshot.telemetry.height = 1080;
        state.snapshot.telemetry.fps = 60.0;
        state.snapshot.telemetry.rtt_ms = 12.0;
        state.snapshot.telemetry.video_bitrate_kbps = 9000;
        state.settings.set_server_setting(
            "enable_dual_mode",
            ServerSettingState {
                value: json!(true),
                ..Default::default()
            },
        );
        state.settings.set_server_setting(
            "second_screen",
            ServerSettingState {
                value: json!(true),
                ..Default::default()
            },
        );
        state.settings.set_server_setting(
            "enable_recording",
            ServerSettingState {
                value: json!(true),
                ..Default::default()
            },
        );
        state.stream_info = StreamPipelineInfo {
            backend: "wayland".to_owned(),
            capture: "pipewire".to_owned(),
            zero_copy: true,
            encoder_name: "nvenc_h264".to_owned(),
            hardware_encode: true,
            decoder_name: "WebCodecs H.264".to_owned(),
            hardware_decode: true,
            gpu_name: "RTX 4080".to_owned(),
            resolution_label: "1920x1080 @ 60 Hz".to_owned(),
        };
        state.audio_devices.inputs.push(AudioDeviceEntry {
            id: "mic-usb".to_owned(),
            label: "USB Studio Mic".to_owned(),
        });
        state.audio_devices.outputs.push(AudioDeviceEntry {
            id: "hdmi-0".to_owned(),
            label: "HDMI Audio".to_owned(),
        });
        for i in 0..24_u64 {
            state.telemetry.push(TelemetrySample {
                timestamp_ms: i * 1000,
                fps: 59.0 + ((i % 3) as f32),
                rtt_ms: 11.5,
                video_bitrate_kbps: 9000,
                audio_bitrate_kbps: 128,
                capture_ms: 1.2,
                encode_ms: 2.8,
                wire_ms: 6.0,
                decode_ms: 1.9,
                present_ms: 1.1,
                gpu_pct: 42.0,
                cpu_pct: 24.0,
                mem_pct: 51.0,
                ..Default::default()
            });
        }
        state.viewer_grants.push(ViewerGrantEntry {
            client_id: "p1".to_owned(),
            label: "Alex".to_owned(),
            has_input: true,
            has_pad: true,
            pad_slot: Some(1),
        });
        state.viewer_grants.push(ViewerGrantEntry {
            client_id: "p2".to_owned(),
            label: "Sam".to_owned(),
            has_input: false,
            has_pad: true,
            pad_slot: Some(2),
        });
        state
    }

    fn assert_full_nav_reachability(tree: &crate::inspect::InspectTree, label: &str) {
        let candidates: Vec<FocusCandidate> = tree
            .elements
            .iter()
            .filter(|el| el.interactive)
            .map(|el| FocusCandidate {
                id: el.id.clone(),
                rect: el.rect,
            })
            .collect();
        if candidates.len() <= 1 {
            return;
        }
        let mut visited = HashSet::new();
        let mut queue = VecDeque::new();
        visited.insert(0_usize);
        queue.push_back(0_usize);
        while let Some(idx) = queue.pop_front() {
            let mut moved = false;
            for dir in [NavDir::Up, NavDir::Down, NavDir::Left, NavDir::Right] {
                if let Some(next) = find_next_focus(candidates[idx].rect, dir, &candidates) {
                    moved = true;
                    if visited.insert(next) {
                        queue.push_back(next);
                    }
                }
            }
            assert!(
                moved,
                "{label}: dead-end interactive element '{}'",
                candidates[idx].id
            );
        }
        assert_eq!(
            visited.len(),
            candidates.len(),
            "{label}: only {}/{} interactive elements reachable via 4-way nav",
            visited.len(),
            candidates.len()
        );
    }

    #[test]
    fn pulse_zero_lints_and_full_reachability_across_all_presets_modes_and_tabs() {
        let mut state = populated_state();

        for preset in ViewportPreset::ALL {
            let metrics = preset.metrics();
            for dark in [true, false] {
                state.theme_dark = dark;

                // Idle draggable kinetic ring activator (resting and hovered).
                state.dashboard_open = false;
                state.hovered_id = None;
                let mut idle_canvas = Canvas::new_inspect(metrics);
                draw(&mut idle_canvas, &state, &metrics, Some("activator"));
                let idle_tree = idle_canvas.into_inspect_tree();
                assert!(
                    idle_tree.lints().is_empty(),
                    "idle {preset:?} dark={dark} lints: {:?}",
                    idle_tree.lints()
                );
                let act = idle_tree
                    .find_id("activator")
                    .expect("activator must exist in idle");
                assert_eq!(act.role, ElementRole::Button);
                assert_eq!(act.region, Some(RegionKind::Osd));
                assert_eq!(act.label, "Selkies");
                assert!(!act.label.contains("PULSE"));
                if !metrics.touch {
                    assert!((act.rect[2] - 26.0).abs() < 0.5);
                    assert!((act.rect[3] - 26.0).abs() < 0.5);
                }

                // Hovered activator blooms cleanly with zero lints.
                state.hovered_id = Some("activator".to_owned());
                let mut hover_canvas = Canvas::new_inspect(metrics);
                draw(&mut hover_canvas, &state, &metrics, Some("activator"));
                let hover_tree = hover_canvas.into_inspect_tree();
                assert!(
                    hover_tree.lints().is_empty(),
                    "hover idle {preset:?} dark={dark} lints: {:?}",
                    hover_tree.lints()
                );
                let act_hover = hover_tree.find_id("activator").expect("hovered activator");
                if !metrics.touch {
                    assert!(act_hover.rect[2] >= 120.0);
                }
                state.hovered_id = None;

                // Open across all 5 bumper tabs.
                state.dashboard_open = true;
                for tab in 0..5 {
                    state.active_tab = tab;
                    let mut canvas = Canvas::new_inspect(metrics);
                    draw(&mut canvas, &state, &metrics, Some("set:stats_overlay:0"));
                    let tree = canvas.into_inspect_tree();
                    assert!(
                        tree.lints().is_empty(),
                        "open {preset:?} dark={dark} tab={tab} lints: {:?}",
                        tree.lints()
                    );
                    assert_full_nav_reachability(
                        &tree,
                        &format!("{preset:?}/dark={dark}/tab={tab}"),
                    );
                }
            }
        }
    }

    #[test]
    fn pulse_uses_selkies_branding_and_direct_wired_ids_without_fake_mpris() {
        let mut state = populated_state();
        state.dashboard_open = true;
        state.media_player = None;
        state.active_tab = 0;
        let metrics = ViewportPreset::Desktop1080p.metrics();

        let mut canvas = Canvas::new_inspect(metrics);
        draw(&mut canvas, &state, &metrics, Some("set:stats_overlay:1"));
        let tree = canvas.into_inspect_tree();
        assert!(tree.lints().is_empty());

        // Never print "PULSE" as app title or show fake "Neon Velocity" MPRIS track.
        assert!(!tree.elements.iter().any(|e| e.label.contains("PULSE")));
        assert!(
            !tree
                .elements
                .iter()
                .any(|e| e.label.contains("Neon Velocity"))
        );
        assert!(tree.find_id("media:play").is_none());
        assert!(tree.find_id("media:pause").is_none());

        // Direct wired IDs present on Tab 0 and Left Rail.
        assert!(tree.find_id("set:stats_overlay:0").is_some());
        assert!(tree.find_id("set:stats_overlay:1").is_some());
        assert!(tree.find_id("set:stats_overlay:2").is_some());
        assert!(tree.find_id("dropdown:open:encoder").is_some());
        assert!(tree.find_id("set:encoder:h264enc").is_some());
        assert!(tree.find_id("set:rate_control_mode:cbr").is_some());
        assert!(tree.find_id("set:rate_control_mode:crf").is_some());
        assert!(tree.find_id("set:transport:websockets").is_some());
        assert!(tree.find_id("set:transport:webrtc").is_some());
        assert!(tree.find_id("control:video.bitrate").is_some());
        assert!(tree.find_id("control:video.framerate").is_some());
        assert!(tree.find_id("control:video.crf").is_some());
        assert!(tree.find_id("control:audio.volume").is_some());
        let apps_el = tree
            .find_id("apps:open")
            .expect("promoted Apps primary workspace card");
        let files_el = tree
            .find_id("files:open")
            .expect("promoted Files primary workspace card");
        let pipe_el = tree
            .find_id("stream:video")
            .expect("live pipeline tile above primary workspace cards");
        let clip_el = tree
            .find_id("clipboard:copy_local")
            .expect("clipboard quick tool below primary workspace cards");
        assert!(
            apps_el.rect[1] > pipe_el.rect[1] && apps_el.rect[1] < clip_el.rect[1],
            "Apps primary card must sit between LIVE PIPELINES and QUICK TOOLS"
        );
        assert!(
            files_el.rect[1] > pipe_el.rect[1] && files_el.rect[1] < clip_el.rect[1],
            "Files primary card must sit between LIVE PIPELINES and QUICK TOOLS"
        );
        assert!(apps_el.rect[3] >= 50.0 && files_el.rect[3] >= 50.0);
        assert!(tree.find_id("display2:open_picker").is_some());

        // Empty file_transfers hides files:open and lets apps:open span full width cleanly.
        state.settings.set_server_setting(
            "file_transfers",
            ServerSettingState {
                value: json!([]),
                ..Default::default()
            },
        );
        let mut no_xfer_canvas = Canvas::new_inspect(metrics);
        draw(&mut no_xfer_canvas, &state, &metrics, Some("apps:open"));
        let no_xfer_tree = no_xfer_canvas.into_inspect_tree();
        assert!(no_xfer_tree.lints().is_empty());
        assert!(no_xfer_tree.find_id("files:open").is_none());
        let wide_apps = no_xfer_tree.find_id("apps:open").expect("full-width Apps");
        assert!(wide_apps.rect[2] > apps_el.rect[2] * 1.5);
        state.settings.set_server_setting(
            "file_transfers",
            ServerSettingState {
                value: json!(["upload", "download"]),
                ..Default::default()
            },
        );

        // Enabling a real MPRIS player surfaces real transport buttons cleanly.
        state.media_player = Some(MediaPlayerInfo {
            id: "spotify".to_owned(),
            state: "playing".to_owned(),
            title: "Solaris".to_owned(),
            artist: "Stellardrone".to_owned(),
            can_next: true,
            can_previous: true,
            can_seek: true,
            length_secs: 240.0,
            position_secs: 60.0,
            ..Default::default()
        });
        let mut media_canvas = Canvas::new_inspect(metrics);
        draw(&mut media_canvas, &state, &metrics, Some("media:pause"));
        let media_tree = media_canvas.into_inspect_tree();
        assert!(media_tree.lints().is_empty());
        assert!(media_tree.find_id("media:previous").is_some());
        assert!(media_tree.find_id("media:pause").is_some());
        assert!(media_tree.find_id("media:next").is_some());
    }

    #[test]
    fn pulse_respects_shell_policy_capabilities_and_live_gamepad_visualizer() {
        let mut state = populated_state();
        state.dashboard_open = true;
        state.active_tab = 3;
        let metrics = ViewportPreset::Desktop1080p.metrics();

        // Locked shell policy hides theme switcher; mobile caps hide seamless.
        state.shell_policy = ShellPolicy::locked(UiShellId::Pulse);
        state.snapshot.capabilities = ClientCapabilities::mobile_native();
        let mut canvas = Canvas::new_inspect(metrics);
        draw(&mut canvas, &state, &metrics, Some("theme:toggle"));
        let tree = canvas.into_inspect_tree();
        assert!(tree.lints().is_empty());
        assert!(!tree.elements.iter().any(|e| e.id.starts_with("shell:")));
        assert!(tree.find_id("mode:seamless").is_none());
        assert!(tree.find_id("set:translucency:0").is_some());
        assert!(tree.find_id("theme:toggle").is_some());
        assert!(tree.find_id("gamepad:touch_toggle").is_some());
        assert!(tree.find_id("gamepad:rumble_toggle").is_some());
        assert!(tree.find_id("share:copy:player2").is_some());

        // Unlocked shell policy exposes `shell:*`, desktop native exposes seamless, and active
        // gamepad renders the live visualizer.
        state.shell_policy = ShellPolicy::allow_all(UiShellId::Pulse);
        state.snapshot.capabilities = ClientCapabilities::desktop_native();
        state.live_gamepads.push(GamepadSnapshot {
            index: 0,
            name: "DualSense Wireless Controller".to_owned(),
            buttons: [
                1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.5, 0.75, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0,
            ],
            axes: [0.25, -0.5, 0.0, 0.4],
        });
        let mut canvas2 = Canvas::new_gpu(metrics);
        draw(&mut canvas2, &state, &metrics, Some("shell:pulse"));
        let (frame, _, tree2) = canvas2.finish();
        assert!(frame.is_some_and(|f| !f.is_empty()));
        assert!(tree2.lints().is_empty());
        assert!(tree2.find_id("mode:seamless").is_some());
        assert!(tree2.find_id("shell:pulse").is_some());
        assert!(tree2.find_id("shell:vector01").is_some());
        assert!(tree2.find_id("selkies_live_gamepad").is_some());
    }

    #[test]
    fn pulse_dual_wing_center_aperture_returns_passthrough() {
        let mut state = populated_state();
        state.dashboard_open = true;
        state.active_tab = 0;
        let metrics = ViewportPreset::Desktop720p.metrics();
        let mut ui = SelkiesUi::new(state, metrics);
        assert!(!ui.state.is_in_hub());
        assert!(ui.last_tree().lints().is_empty());
        assert_eq!(
            ui.hit_test(640.0, 360.0),
            HitResult::PassThrough,
            "center aperture must return HitResult::PassThrough"
        );
        // Clicking inside either wing returns UiControl, never PassThrough.
        assert_eq!(ui.hit_test(120.0, 360.0), HitResult::UiControl);
        assert_eq!(ui.hit_test(1100.0, 360.0), HitResult::UiControl);

        // Full SelkiesUi 4-way gamepad navigation audit across all 6 presets and 5 tabs.
        for preset in ViewportPreset::ALL {
            ui.metrics = preset.metrics();
            for tab in 0..5 {
                ui.state.active_tab = tab;
                let nav = ui.audit_nav();
                assert_eq!(
                    nav.reachable, nav.total_interactive,
                    "SelkiesUi audit_nav unreachable on {preset:?} tab={tab}: {nav:?}"
                );
                assert!(
                    nav.dead_ends.is_empty(),
                    "SelkiesUi audit_nav dead ends on {preset:?} tab={tab}: {:?}",
                    nav.dead_ends
                );
            }
        }
    }

    #[test]
    fn pulse_gpu_springs_animate_activator_and_wing_slides() {
        let mut state = populated_state();
        state.dashboard_open = false;
        let metrics = ViewportPreset::Desktop1080p.metrics();
        let mut ui = SelkiesUi::new(state, metrics);

        // Resting idle activator on desktop is 26x26.
        let rest_rect = ui.last_tree().find_id("activator").expect("activator").rect;
        assert!((rest_rect[2] - 26.0).abs() < 0.5);

        // Hover spring blooms activator smoothly toward 132x32 on GPU.
        ui.state.motion.activator_hover.set_target(1.0);
        assert!(ui.tick(32, true));
        let frame = ui.draw_gpu();
        assert!(!frame.is_empty());
        let mid_rect = ui.last_tree().find_id("activator").expect("activator").rect;
        assert!(mid_rect[2] > 26.0 && mid_rect[2] <= 132.5);

        // Opening dashboard slides wings smoothly in via open_spring on GPU.
        let _ = widgets::dispatch_action("activator", &mut ui.state);
        assert!(ui.tick(32, true));
        let open_frame = ui.draw_gpu();
        assert!(!open_frame.is_empty());
        assert!(ui.state.motion.open_spring.current > 0.0);
    }

    #[test]
    fn pulse_display_audio_telemetry_tabs_and_secondary_display_gates_work() {
        let mut state = populated_state();
        state.dashboard_open = true;
        let metrics = ViewportPreset::Desktop1080p.metrics();

        // Tab 1 (Display): Add Second Display + DPI & Resolution dropdowns.
        state.active_tab = 1;
        let mut c1 = Canvas::new_inspect(metrics);
        draw(&mut c1, &state, &metrics, Some("display2:open_picker"));
        let t1 = c1.into_inspect_tree();
        assert!(t1.lints().is_empty());
        assert!(t1.find_id("display2:open_picker").is_some());
        assert!(t1.find_id("dropdown:open:scaling_dpi").is_some());
        assert!(t1.find_id("dropdown:open:resolution").is_some());

        // Tab 2 (Audio): Audio bitrate slider + input/output device dropdowns.
        state.active_tab = 2;
        let mut c2 = Canvas::new_inspect(metrics);
        draw(&mut c2, &state, &metrics, Some("control:audio.bitrate"));
        let t2 = c2.into_inspect_tree();
        assert!(t2.lints().is_empty());
        assert!(t2.find_id("control:audio.bitrate").is_some());
        assert!(t2.find_id("dropdown:open:audio_input").is_some());
        assert!(t2.find_id("dropdown:open:audio_output").is_some());

        // Tab 4 (Telemetry): Diagnostics trigger + dynamic 12 WS / 16 WebRTC tiles.
        state.active_tab = 4;
        state.snapshot.transport = TransportKind::WebSockets;
        let mut c4_ws = Canvas::new_inspect(metrics);
        draw(&mut c4_ws, &state, &metrics, Some("modal:diagnostics"));
        let t4_ws = c4_ws.into_inspect_tree();
        assert!(t4_ws.lints().is_empty());
        assert!(t4_ws.find_id("modal:diagnostics").is_some());
        let ws_tiles = t4_ws
            .elements
            .iter()
            .filter(|e| e.id.starts_with("tile:"))
            .count();
        assert_eq!(ws_tiles, 12);

        state.snapshot.transport = TransportKind::WebRtc;
        let mut c4_rtc = Canvas::new_inspect(metrics);
        draw(&mut c4_rtc, &state, &metrics, Some("modal:diagnostics"));
        let t4_rtc = c4_rtc.into_inspect_tree();
        assert!(t4_rtc.lints().is_empty());
        let rtc_tiles = t4_rtc
            .elements
            .iter()
            .filter(|e| e.id.starts_with("tile:"))
            .count();
        assert_eq!(rtc_tiles, 16);

        // Secondary display hides Add Display and primary pipeline tiles.
        state.is_secondary_display = true;
        state.active_tab = 1;
        let mut c_sec = Canvas::new_inspect(metrics);
        draw(&mut c_sec, &state, &metrics, Some("set:stats_overlay:0"));
        let t_sec = c_sec.into_inspect_tree();
        assert!(t_sec.lints().is_empty());
        assert!(t_sec.find_id("display2:open_picker").is_none());
        assert!(t_sec.find_id("stream:video").is_none());
    }

    #[test]
    fn pulse_secondary_display_extreme_viewports_and_all_activator_edges_zero_panics_and_lints() {
        let mut state = populated_state();

        // 1. All 4 snapped activator edges (plus Free) across desktop and touch, resting & hovered.
        let edges = [
            (ActivatorEdge::Top, 0.5_f32, 0.0_f32),
            (ActivatorEdge::Bottom, 0.5_f32, 1.0_f32),
            (ActivatorEdge::Left, 0.0_f32, 0.5_f32),
            (ActivatorEdge::Right, 1.0_f32, 0.5_f32),
            (ActivatorEdge::Free, 0.35_f32, 0.4_f32),
        ];
        for (edge, xf, yf) in edges {
            state.activator.user_positioned = true;
            state.activator.edge = edge;
            state.activator.x_frac = xf;
            state.activator.y_frac = yf;
            state.dashboard_open = false;

            for metrics in [
                ViewportPreset::Desktop1080p.metrics(),
                ViewportPreset::MobilePortrait.metrics(),
                ViewportPreset::MobileLandscape.metrics(),
                DisplayMetrics {
                    width: 2560,
                    height: 1440,
                    ..DisplayMetrics::default()
                },
            ] {
                let safe = metrics.safe_rect();
                for hovered in [false, true] {
                    state.hovered_id = if hovered {
                        Some("activator".to_owned())
                    } else {
                        None
                    };
                    state.motion.activator_hover.current = if hovered { 1.0 } else { 0.0 };
                    let mut canvas = Canvas::new_gpu(metrics);
                    draw(&mut canvas, &state, &metrics, Some("activator"));
                    let (_, _, tree) = canvas.finish();
                    assert!(
                        tree.lints().is_empty(),
                        "activator edge={edge:?} hovered={hovered} {}x{} lints: {:?}",
                        metrics.width,
                        metrics.height,
                        tree.lints()
                    );
                    let act = tree.find_id("activator").expect("activator element");
                    let expected_margin = if metrics.touch { 8.0 } else { 2.0 };
                    // Strictly inside safe bounds with >= edge margin and zero clipping.
                    assert!(act.rect[0] >= safe[0] + expected_margin - 0.5);
                    assert!(act.rect[1] >= safe[1] + expected_margin - 0.5);
                    assert!(act.rect[0] + act.rect[2] <= safe[0] + safe[2] - expected_margin + 0.5);
                    assert!(act.rect[1] + act.rect[3] <= safe[1] + safe[3] - expected_margin + 0.5);
                    if metrics.touch {
                        assert!(act.rect[2] >= TOUCH_MIN_PX - 0.5);
                        assert!(act.rect[3] >= TOUCH_MIN_PX - 0.5);
                    } else if !hovered {
                        assert!((act.rect[2] - 26.0).abs() < 0.5);
                        assert!((act.rect[3] - 26.0).abs() < 0.5);
                    } else {
                        assert!((act.rect[2] - 132.0).abs() < 0.5);
                        assert!((act.rect[3] - 32.0).abs() < 0.5);
                    }
                    // Anchored flush to the snapped edge margin (8px touch, 6px desktop).
                    match edge {
                        ActivatorEdge::Top => {
                            assert!((act.rect[1] - (safe[1] + expected_margin)).abs() < 1.0)
                        }
                        ActivatorEdge::Bottom => assert!(
                            ((act.rect[1] + act.rect[3]) - (safe[1] + safe[3] - expected_margin))
                                .abs()
                                < 1.0
                        ),
                        ActivatorEdge::Left => {
                            assert!((act.rect[0] - (safe[0] + expected_margin)).abs() < 1.0)
                        }
                        ActivatorEdge::Right => assert!(
                            ((act.rect[0] + act.rect[2]) - (safe[0] + safe[2] - expected_margin))
                                .abs()
                                < 1.0
                        ),
                        ActivatorEdge::Free => {}
                    }
                }
            }
        }
        state.hovered_id = None;
        state.activator.user_positioned = false;

        // 2. Extreme viewports + secondary display (`#display2`) + all 5 tabs + all 4 edges.
        let extreme_viewports = [
            (1_u32, 1_u32),
            (64, 64),
            (200, 120),
            (2560, 1440),
            (3840, 2160),
        ];
        for &(vw, vh) in &extreme_viewports {
            let metrics = DisplayMetrics {
                width: vw,
                height: vh,
                ..DisplayMetrics::default()
            };
            for secondary in [false, true] {
                state.is_secondary_display = secondary;

                // Minimized activator across all 4 edges at this viewport.
                state.dashboard_open = false;
                for (edge, xf, yf) in [
                    (ActivatorEdge::Top, 0.5, 0.0),
                    (ActivatorEdge::Bottom, 0.5, 1.0),
                    (ActivatorEdge::Left, 0.0, 0.5),
                    (ActivatorEdge::Right, 1.0, 0.5),
                ] {
                    state.activator.user_positioned = true;
                    state.activator.edge = edge;
                    state.activator.x_frac = xf;
                    state.activator.y_frac = yf;
                    for hovered in [false, true] {
                        state.hovered_id = if hovered {
                            Some("activator".to_owned())
                        } else {
                            None
                        };
                        let mut c = Canvas::new_inspect(metrics);
                        draw(&mut c, &state, &metrics, Some("activator"));
                        let tree = c.into_inspect_tree();
                        assert!(
                            tree.lints().is_empty(),
                            "idle {vw}x{vh} sec={secondary} edge={edge:?} hov={hovered} lints: {:?}",
                            tree.lints()
                        );
                    }
                }
                state.hovered_id = None;

                // Open OSD across all 5 tabs.
                state.dashboard_open = true;
                for tab in 0..5 {
                    state.active_tab = tab;
                    let mut c = Canvas::new_inspect(metrics);
                    draw(&mut c, &state, &metrics, Some("close_dashboard"));
                    let tree = c.into_inspect_tree();
                    assert!(
                        tree.lints().is_empty(),
                        "open {vw}x{vh} sec={secondary} tab={tab} lints: {:?}",
                        tree.lints()
                    );
                    if vw >= 2560 && tab == 0 {
                        // Video tab exposes conditional Lossless Still + Use CPU toggles.
                        assert!(tree.find_id("control:video.lossless_still").is_some());
                        assert!(tree.find_id("control:video.use_cpu").is_some());
                        // Footer legend communicates the Guide / LB+RB+Start combo.
                        let legend = tree
                            .find_id("selkies_input_legend")
                            .expect("prompt legend element");
                        assert!(legend.label.contains("Guide / LB+RB+Start"));
                        // Content-fitted wings stay compact instead of stretching to 1440/2160.
                        for reg in &tree.regions {
                            if reg.label == "Quick Session Rail"
                                || reg.label == "Configuration Blade"
                            {
                                assert!(
                                    reg.rect[3] < 720.0,
                                    "{} stretched to {}px on {vw}x{vh} (sec={secondary})",
                                    reg.label,
                                    reg.rect[3]
                                );
                            }
                        }
                    }
                }
            }
        }

        // 3. `#display2` with locked/disabled settings (empty rows edge case) never panics.
        state.is_secondary_display = true;
        state.dashboard_open = true;
        state.active_tab = 0;
        for key in [
            "ui_sidebar_show_files",
            "ui_sidebar_show_apps",
            "ui_sidebar_show_clipboard",
            "ui_sidebar_show_sharing",
            "ui_sidebar_show_fullscreen",
            "ui_sidebar_show_gaming_mode",
            "enable_recording",
            "enable_dual_mode",
            "enable_rate_control",
        ] {
            state.settings.set_server_setting(
                key,
                ServerSettingState {
                    value: json!(false),
                    locked: true,
                    ..Default::default()
                },
            );
        }
        for preset in ViewportPreset::ALL {
            let metrics = preset.metrics();
            let mut c = Canvas::new_inspect(metrics);
            draw(&mut c, &state, &metrics, Some("close_dashboard"));
            let tree = c.into_inspect_tree();
            assert!(
                tree.lints().is_empty(),
                "locked #display2 {preset:?} lints: {:?}",
                tree.lints()
            );
        }
    }

    #[test]
    fn pulse_mobile_portrait_and_landscape_scroll_exposes_all_encoders_sliders_and_toggles() {
        let mobile_viewports = [
            (
                "MobilePortrait 390x844",
                ViewportPreset::MobilePortrait.metrics(),
            ),
            (
                "MobileLandscape 844x390",
                ViewportPreset::MobileLandscape.metrics(),
            ),
            (
                "PhonePortrait 360x740",
                DisplayMetrics {
                    width: 360,
                    height: 740,
                    scale: 3.0,
                    insets: [28.0, 0.0, 24.0, 0.0],
                    touch: true,
                    dark_mode: true,
                },
            ),
            (
                "PhonePortrait 412x915",
                DisplayMetrics {
                    width: 412,
                    height: 915,
                    scale: 3.0,
                    insets: [32.0, 0.0, 24.0, 0.0],
                    touch: true,
                    dark_mode: true,
                },
            ),
            (
                "PhoneLandscape 915x412",
                DisplayMetrics {
                    width: 915,
                    height: 412,
                    scale: 3.0,
                    insets: [0.0, 32.0, 20.0, 32.0],
                    touch: true,
                    dark_mode: true,
                },
            ),
        ];

        for (label, metrics) in mobile_viewports {
            let mut state = populated_state();
            state.dashboard_open = true;
            state.active_tab = 0;

            let mut c0 = Canvas::new_inspect(metrics);
            draw(&mut c0, &state, &metrics, Some("close_dashboard"));
            let t0 = c0.into_inspect_tree();
            assert!(
                t0.lints().is_empty(),
                "{label} scroll=0 lints: {:?}",
                t0.lints()
            );
            assert!(
                t0.find_id("selkies_input_legend").is_none(),
                "{label}: bottom gamepad legend must be hidden on touch"
            );

            let area = t0
                .scroll_area("shell")
                .expect("mobile PULSE must register scroll_area(\"shell\")")
                .clone();
            assert!(
                area.content_height > area.viewport[3],
                "{label}: expected scrollable content_height ({}) > viewport_h ({})",
                area.content_height,
                area.viewport[3]
            );
            let max_scroll = area.max_scroll();
            assert!(max_scroll > 0.0, "{label}: max_scroll must be positive");

            // Walk through the entire scrollable sheet via `state.shell_scroll` (plus rubber-band
            // overscroll at both ends) and collect every rendered element ID with zero lints.
            let mut seen_ids: HashSet<String> = HashSet::new();
            let step = (area.viewport[3] * 0.55).max(80.0);
            let mut pos = 0.0_f32;
            loop {
                state.shell_scroll.pos = pos.min(max_scroll);
                state.shell_scroll.overscroll.offset = 0.0;
                let mut c = Canvas::new_gpu(metrics);
                draw(&mut c, &state, &metrics, None);
                let (frame, _, tree) = c.finish();
                assert!(frame.is_some_and(|f| !f.is_empty()));
                assert!(
                    tree.lints().is_empty(),
                    "{label} pos={pos:.1} lints: {:?}",
                    tree.lints()
                );
                for el in &tree.elements {
                    seen_ids.insert(el.id.clone());
                }
                if pos >= max_scroll {
                    break;
                }
                pos = (pos + step).min(max_scroll);
            }

            // Verify rubber-band overscroll offsets at top and bottom produce zero lints.
            for (edge_pos, bounce) in [(0.0_f32, -24.0_f32), (max_scroll, 24.0_f32)] {
                state.shell_scroll.pos = edge_pos;
                state.shell_scroll.overscroll.offset = bounce;
                let mut c = Canvas::new_inspect(metrics);
                draw(&mut c, &state, &metrics, None);
                let tree = c.into_inspect_tree();
                assert!(
                    tree.lints().is_empty(),
                    "{label} overscroll pos={edge_pos} bounce={bounce} lints: {:?}",
                    tree.lints()
                );
            }

            // Every encoder chip (all 5: H.264, H.265, VP8, VP9, AV1), rate control, all sliders,
            // color/paint-over toggles, and quick-rail controls must be present with zero drops.
            for required_id in [
                "close_dashboard",
                "modal:palette",
                "tab:0",
                "tab:1",
                "tab:2",
                "tab:3",
                "tab:4",
                "set:stats_overlay:0",
                "set:stats_overlay:1",
                "set:stats_overlay:2",
                "apps:open",
                "files:open",
                "clipboard:copy_local",
                "disconnect",
                "dropdown:open:encoder",
                "set:encoder:h264enc",
                "set:encoder:h265enc",
                "set:encoder:vp8enc",
                "set:encoder:vp9enc",
                "set:encoder:av1enc",
                "set:rate_control_mode:cbr",
                "set:rate_control_mode:crf",
                "control:video.bitrate",
                "control:video.framerate",
                "control:video.crf",
                "control:video.chroma_444",
                "control:video.ten_bit",
                "control:video.paint_over",
            ] {
                assert!(
                    seen_ids.contains(required_id),
                    "{label}: missing expected control '{required_id}' across scroll range"
                );
            }
        }
    }
}
