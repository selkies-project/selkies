/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Shell 02 (`AURA`): Scandinavian spatial glass Selkies dashboard.
//!
//! AURA pairs Midnight Glass (dark) or Daylight Frost (light) translucent surfaces with iridescent
//! pearl-rose, lavender, and aqua accents across a GPU-animated, progressive two-tier Selkies
//! control surface:
//! - **Minimized Activator (`!state.dashboard_open && open_t <= 0.01`)**: a draggable `26x26` px
//!   frosted iridescent pearl orb (`"activator"`, `>= 48x48` px on touch) positioned via
//!   [`crate::state::ActivatorState::effective_position`]. On GPU pointer hover, it smoothly
//!   blooms with a soft rose-lavender-aqua radial glow into a `142x34` px pearl glass capsule
//!   showing the live session title and FPS (or a pulsing crimson dot while recording).
//! - **Tier-1 Spatial Bento Capsule (`state.dashboard_open || open_t > 0.01`)**: blooms smoothly
//!   out of the activator on GPU via [`ui_kit::lerp_rect`] (snapping cleanly on CPU and Inspect),
//!   combining the Selkies header (`state.app_title()`, [`ui_kit::draw_selkies_mark`], and live
//!   [`crate::state::StreamPipelineInfo`] subtitle), a Hero Health Card with antialiased
//!   [`Canvas::arc_ring`] FPS gauge, capability-gated stream toggles, and Stats HUD trigger,
//!   file-driven Experience Profiles (`preset:*`), a 3-column Quick Controls bento grid (Audio &
//!   Devices, Display & Capture, Glass & Theme with direct `set:translucency:0..3`,
//!   `set:stats_overlay:0..2`, and policy-gated `shell:*`), a conditional bottom bento showing
//!   live MPRIS playback only when a real remote player is active (and Gamepads & Session Tools
//!   otherwise), and a capability-gated Workspace Dock.
//! - **Tier-2 Slide-Over Glass Drawer (`state.drawer_open || drawer_t > 0.01`)**: slides in from
//!   the right edge on desktop/tablet (or replaces the sheet on compact viewports) with an
//!   animated sliding tab indicator across `Video`, `Display`, `Audio/Pad`, and `Stats`, wired to
//!   real direct selectors, dropdown popovers, draggable sliders, [`ui_kit::toggle_switch_animated`],
//!   [`ui_kit::live_gamepad_visualizer`], live [`Canvas::area_sparkline`], latency waterfall,
//!   pipeline audit, and 12 WebSockets / 16 WebRTC telemetry tiles.

use crate::contract::{ConnectionStatus, DisplayMode, SettingPrecedence, TransportKind, UiShellId};
use crate::controls::{ControlCategory, ControlSpec, ControlWidgetKind, filter_controls};
use crate::draw::{Canvas, TextAlign};
use crate::font::Face;
use crate::i18n::{Locale, Translator};
use crate::icons::ui as icon;
use crate::input::DisplayMetrics;
use crate::inspect::{ElementRole, RegionKind};
use crate::presets::QualityPreset;
use crate::settings::ConditionalContext;
use crate::state::{MediaPlayerInfo, RenderableFlags, StatsOverlayMode, UiState};
use crate::theme::{Color, ShellPalette, ThemeMode, Translucency};
use crate::ui_kit;
use crate::widgets;

/// Minimum touch target dimension in logical pixels when `metrics.touch` is `true`.
const TOUCH_HIT_PX: f32 = 48.0;
/// Standard gutter between interactive elements.
const GAP: f32 = 8.0;
/// Compact gutter inside dense bento cards.
const TIGHT_GAP: f32 = 6.0;

/// Iridescent pearl-rose primary accent (`#f3a4cf`).
const PEARL_ROSE: Color = Color::hex(0xf3a4cf);
/// Iridescent lavender mid-stop accent (`#c2b0f8`).
const PEARL_VIOLET: Color = Color::hex(0xc2b0f8);
/// Iridescent nordic aqua end-stop accent (`#89e3e8`).
const PEARL_AQUA: Color = Color::hex(0x89e3e8);
/// High-contrast dark ink paired with luminous pearl-gradient surfaces (> 10:1 contrast).
const PEARL_INK: Color = Color::hex(0x111522);

/// Mode- and translucency-aware visual tokens for Midnight Glass and Daylight Frost surfaces.
#[derive(Clone, Copy)]
struct AuraTheme {
    dark: bool,
    capsule_top: Color,
    capsule_bot: Color,
    card_top: Color,
    card_bot: Color,
    chip_bg: Color,
    chip_active_top: Color,
    chip_active_bot: Color,
    recessed: Color,
    border: Color,
    border_strong: Color,
    active_border: Color,
    specular_alpha: u8,
    shadow: Color,
    accent_ink: Color,
    emerald: Color,
    amber: Color,
    rose_danger: Color,
    text_muted: Color,
    kicker: Color,
}

impl AuraTheme {
    /// Builds AURA's Midnight Glass or Daylight Frost tokens for `tier` and `alpha_scale`.
    fn build(dark: bool, tier: Translucency, alpha_scale: f32) -> Self {
        let ga = scale_u8(tier.glass_alpha(), alpha_scale);
        let card_a = scale_u8(tier.glass_alpha().saturating_sub(14).max(168), alpha_scale);
        let chip_a = scale_u8(tier.glass_alpha().saturating_add(14), alpha_scale);
        if dark {
            Self {
                dark: true,
                capsule_top: Color::hex(0x131826).with_alpha(ga),
                capsule_bot: Color::hex(0x0d111a).with_alpha(ga),
                card_top: Color::hex(0x171d2e).with_alpha(card_a),
                card_bot: Color::hex(0x121726).with_alpha(card_a),
                chip_bg: Color::hex(0x1e263a).with_alpha(chip_a),
                chip_active_top: Color::rgba(243, 164, 207, scale_u8(48, alpha_scale)),
                chip_active_bot: Color::rgba(194, 176, 248, scale_u8(36, alpha_scale)),
                recessed: Color::rgba(9, 12, 20, scale_u8(178, alpha_scale)),
                border: Color::rgba(255, 255, 255, scale_u8(32, alpha_scale)),
                border_strong: Color::rgba(255, 255, 255, scale_u8(60, alpha_scale)),
                active_border: Color::rgba(243, 164, 207, scale_u8(170, alpha_scale)),
                specular_alpha: scale_u8(44, alpha_scale),
                shadow: Color::rgba(3, 6, 14, scale_u8(178, alpha_scale)),
                accent_ink: PEARL_ROSE,
                emerald: Color::hex(0x34d399),
                amber: Color::hex(0xf59e0b),
                rose_danger: Color::hex(0xfb7185),
                text_muted: Color::hex(0x9fa9c0),
                kicker: Color::hex(0x98a4bd),
            }
        } else {
            Self {
                dark: false,
                capsule_top: Color::hex(0xf8fafe).with_alpha(ga),
                capsule_bot: Color::hex(0xf1f5fc).with_alpha(ga),
                card_top: Color::hex(0xffffff).with_alpha(card_a),
                card_bot: Color::hex(0xf5f7fd).with_alpha(card_a),
                chip_bg: Color::hex(0xe9eef9).with_alpha(chip_a),
                chip_active_top: Color::rgba(196, 63, 136, scale_u8(32, alpha_scale)),
                chip_active_bot: Color::rgba(111, 92, 224, scale_u8(26, alpha_scale)),
                recessed: Color::rgba(222, 229, 243, scale_u8(198, alpha_scale)),
                border: Color::rgba(20, 30, 52, scale_u8(30, alpha_scale)),
                border_strong: Color::rgba(20, 30, 52, scale_u8(60, alpha_scale)),
                active_border: Color::rgba(180, 46, 119, scale_u8(148, alpha_scale)),
                specular_alpha: scale_u8(210, alpha_scale),
                shadow: Color::rgba(17, 26, 46, scale_u8(46, alpha_scale)),
                accent_ink: Color::hex(0xb42e77),
                emerald: Color::hex(0x059669),
                amber: Color::hex(0xb45309),
                rose_danger: Color::hex(0xbe123c),
                text_muted: Color::hex(0x4b5875),
                kicker: Color::hex(0x4f5d7a),
            }
        }
    }

    /// Returns the opaque composited base capsule color over `bg_canvas` for contrast checks.
    fn capsule_bg_solid(&self, bg_canvas: Color) -> Color {
        self.capsule_top
            .lerp(self.capsule_bot, 0.5)
            .blend_over(bg_canvas)
    }

    /// Returns the opaque composited card color over `parent_bg` for contrast checks.
    fn card_bg_solid(&self, parent_bg: Color) -> Color {
        self.card_top.lerp(self.card_bot, 0.5).blend_over(parent_bg)
    }
}

/// Shared per-frame drawing context passed across AURA layout helpers.
struct AuraCtx<'a> {
    state: &'a UiState,
    metrics: &'a DisplayMetrics,
    palette: &'a ShellPalette,
    theme: AuraTheme,
    translator: &'a Translator,
    focused_id: Option<&'a str>,
    r: RenderableFlags,
    open_t: f32,
}

impl AuraCtx<'_> {
    /// Returns smooth GPU hover intensity in `[0.0, 1.0]` for element `id` (`0.0` on CPU/Inspect).
    fn hover_t(&self, canvas: &Canvas, id: &str) -> f32 {
        if canvas.is_gpu() {
            self.state.motion.hover_value(id)
        } else {
            0.0
        }
    }

    /// Returns smooth GPU toggle slide fraction in `[0.0, 1.0]` (instant snap on CPU/Inspect).
    fn toggle_t(&self, canvas: &Canvas, key: &str, active: bool) -> f32 {
        if canvas.is_gpu() {
            self.state.motion.toggle_value(key, active)
        } else if active {
            1.0
        } else {
            0.0
        }
    }
}

/// Draws one complete AURA shell frame onto `canvas`.
///
/// Renders either the tiny draggable morphing pearl orb activator when minimized or the
/// GPU-animated Tier-1 Spatial Bento Capsule and optional Tier-2 Slide-Over Glass Drawer strictly
/// inside `metrics.safe_rect()`. Only the capsule and drawer rectangles are registered as regions
/// so clicks outside them trigger [`crate::runtime::HitResult::BackdropDismiss`].
pub fn draw(
    canvas: &mut Canvas,
    state: &UiState,
    metrics: &DisplayMetrics,
    focused_id: Option<&str>,
) {
    let safe = metrics.safe_rect();
    if safe[2] <= 0.0 || safe[3] <= 0.0 {
        return;
    }

    let r = state.renderable();
    let open_t = if canvas.is_gpu() {
        state.motion.open_spring.current.clamp(0.0, 1.0)
    } else if state.dashboard_open {
        1.0
    } else {
        0.0
    };
    let drawer_t = if canvas.is_gpu() {
        state.motion.drawer_spring.current.clamp(0.0, 1.0)
    } else if state.drawer_open {
        1.0
    } else {
        0.0
    };

    let mode = if state.theme_dark {
        ThemeMode::Dark
    } else {
        ThemeMode::Light
    };
    let tier = translucency_tier(state.translucency);
    let palette = ShellPalette::for_shell(UiShellId::Aura, mode, tier);
    let alpha_scale = if canvas.is_gpu() && (state.dashboard_open || open_t > 0.01) {
        open_t.clamp(0.12, 1.0)
    } else {
        1.0
    };
    let theme = AuraTheme::build(state.theme_dark, tier, alpha_scale);
    let translator = state.translator();

    let ctx = AuraCtx {
        state,
        metrics,
        palette: &palette,
        theme,
        translator: &translator,
        focused_id,
        r,
        open_t,
    };

    if !state.dashboard_open && open_t <= 0.01 {
        if r.chrome || r.connection_indicator {
            draw_morphing_activator(canvas, &ctx, safe);
        }
        return;
    }

    let resting_orb = activator_rect_for(state, safe, metrics.touch, 0.0);
    let compact = metrics.width < 780 || safe[3] < 500.0;

    if compact {
        let pad_x = if safe[2] < 420.0 { 8.0 } else { 6.0 };
        let target_sheet = [
            safe[0] + pad_x,
            safe[1] + 6.0,
            (safe[2] - pad_x * 2.0).max(200.0),
            (safe[3] - 12.0).max(160.0),
        ];
        let animating_open = canvas.is_gpu() && open_t < 0.995;
        let sheet_rect = if animating_open {
            ui_kit::lerp_rect(resting_orb, target_sheet, open_t)
        } else {
            target_sheet
        };

        if animating_open && (open_t < 0.35 || sheet_rect[2] < 200.0 || sheet_rect[3] < 160.0) {
            draw_capsule_shell(canvas, &ctx, sheet_rect, 20.0);
            return;
        }

        if animating_open {
            canvas.push_clip(sheet_rect);
        }
        if state.drawer_open || (canvas.is_gpu() && drawer_t > 0.5) {
            let slide_x = if canvas.is_gpu() && drawer_t < 0.995 {
                safe[2] * (1.0 - drawer_t)
            } else {
                0.0
            };
            let drawer_rect = [
                sheet_rect[0] + slide_x,
                sheet_rect[1],
                sheet_rect[2],
                sheet_rect[3],
            ];
            draw_tier2_drawer(canvas, &ctx, drawer_rect, true);
        } else if safe[3] < 500.0 && safe[2] >= 540.0 {
            draw_mobile_landscape_capsule(canvas, &ctx, sheet_rect);
        } else {
            draw_mobile_portrait_capsule(canvas, &ctx, sheet_rect);
        }
        if animating_open {
            canvas.pop_clip();
        }
        return;
    }

    // Desktop / tablet progressive layout: capsule smoothly shifts left as drawer slides in.
    let drawer_w = (safe[2] * 0.30).clamp(356.0, 412.0);
    let drawer_h = (safe[3] - 28.0).min(744.0);
    let target_drawer_x = safe[0] + safe[2] - drawer_w - 16.0;
    let drawer_y = safe[1] + (safe[3] - drawer_h) * 0.5;

    let centered_cap_w = (safe[2] - 40.0).min(860.0);
    let cap_h = (safe[3] - 28.0).min(if metrics.touch { 744.0 } else { 692.0 });
    let cap_y = safe[1] + (safe[3] - cap_h) * 0.5;
    let centered_cap = [
        safe[0] + (safe[2] - centered_cap_w) * 0.5,
        cap_y,
        centered_cap_w,
        cap_h,
    ];

    let avail_left_w = (target_drawer_x - (safe[0] + 16.0) - 14.0).max(320.0);
    let docked_cap_w = avail_left_w.min(860.0);
    let docked_cap = [
        safe[0] + 16.0 + ((avail_left_w - docked_cap_w) * 0.5).max(0.0),
        cap_y,
        docked_cap_w,
        cap_h,
    ];

    let target_cap = ui_kit::lerp_rect(centered_cap, docked_cap, drawer_t);
    let animating_open = canvas.is_gpu() && open_t < 0.995;
    let cap_rect = if animating_open {
        ui_kit::lerp_rect(resting_orb, target_cap, open_t)
    } else {
        target_cap
    };

    if animating_open && (open_t < 0.35 || cap_rect[2] < 220.0 || cap_rect[3] < 160.0) {
        draw_capsule_shell(canvas, &ctx, cap_rect, 22.0);
        return;
    }

    if animating_open {
        canvas.push_clip(cap_rect);
    }
    draw_tier1_desktop_capsule(canvas, &ctx, cap_rect);
    if animating_open {
        canvas.pop_clip();
    }

    if state.drawer_open || drawer_t > 0.01 {
        let slide_offset = if canvas.is_gpu() {
            (drawer_w + 24.0) * (1.0 - drawer_t)
        } else {
            0.0
        };
        let drawer_rect = [target_drawer_x + slide_offset, drawer_y, drawer_w, drawer_h];
        let drawer_clip = canvas.is_gpu() && drawer_t < 0.995;
        if drawer_clip {
            canvas.push_clip(safe);
        }
        draw_tier2_drawer(canvas, &ctx, drawer_rect, false);
        if drawer_clip {
            canvas.pop_clip();
        }
    }
}

/// Computes the activator bounding rectangle positioned via
/// [`crate::state::ActivatorState::effective_position`] and clamped strictly inside `safe`.
fn activator_rect_for(state: &UiState, safe: [f32; 4], touch: bool, hover_t: f32) -> [f32; 4] {
    let ht = hover_t.clamp(0.0, 1.0);
    let (w, h) = if touch {
        let w = (TOUCH_HIT_PX + (152.0 - TOUCH_HIT_PX) * ht).min((safe[2] - 8.0).max(TOUCH_HIT_PX));
        (w, TOUCH_HIT_PX)
    } else {
        let w = (26.0 + (142.0 - 26.0) * ht).min((safe[2] - 8.0).max(26.0));
        let h = 26.0 + (34.0 - 26.0) * ht;
        (w, h)
    };

    let (x_frac, y_frac, _edge) = state.activator.effective_position(UiShellId::Aura);
    let cx = safe[0] + x_frac.clamp(0.0, 1.0) * safe[2];
    let cy = safe[1] + y_frac.clamp(0.0, 1.0) * safe[3];
    let pad = 4.0_f32.min((safe[2] - w).max(0.0) * 0.5);
    let pad_y = 4.0_f32.min((safe[3] - h).max(0.0) * 0.5);
    let x = (cx - w * 0.5).clamp(safe[0] + pad, (safe[0] + safe[2] - w - pad).max(safe[0]));
    let y = (cy - h * 0.5).clamp(
        safe[1] + pad_y,
        (safe[1] + safe[3] - h - pad_y).max(safe[1]),
    );
    [x, y, w, h]
}

/// Draws the tiny draggable morphing pearl orb activator (`"activator"`, `RegionKind::Osd`).
///
/// Resting on desktop, it is a `26x26` px frosted iridescent pearl orb (`>= 48x48` px on touch).
/// Hovering smoothly blooms it into a `142x34` px pearl glass capsule showing the session title
/// and live FPS readout.
fn draw_morphing_activator(canvas: &mut Canvas, aura: &AuraCtx<'_>, safe: [f32; 4]) {
    let focused = aura.focused_id == Some("activator");
    let hover_t = if canvas.is_gpu() {
        aura.state.motion.activator_hover.current.clamp(0.0, 1.0)
    } else if aura.state.hovered_id.as_deref() == Some("activator") {
        1.0
    } else {
        0.0
    };
    let rect = activator_rect_for(aura.state, safe, aura.metrics.touch, hover_t);
    let radius = rect[3] * 0.5;
    let cx = rect[0] + rect[2] * 0.5;
    let cy = rect[1] + rect[3] * 0.5;

    let bg_solid = aura.theme.capsule_bg_solid(aura.palette.bg_canvas);
    let fg = best_ink(bg_solid, aura.palette);
    let status_col = if aura.state.recording.active {
        aura.theme.rose_danger
    } else {
        status_color(aura.state.snapshot.status, &aura.theme)
    };
    let label = activator_capsule_label(aura.state);

    canvas.begin_region(RegionKind::Osd, "Selkies Activator", rect);

    if canvas.is_gpu() {
        let bloom_a = scale_u8(78, 0.38 + hover_t * 0.62);
        canvas.radial_glow(
            [cx - rect[2] * 0.18, cy],
            rect[2].max(rect[3]) * 0.65,
            PEARL_ROSE.with_alpha(bloom_a),
        );
        canvas.radial_glow(
            [cx, cy],
            rect[2].max(rect[3]) * 0.72,
            PEARL_VIOLET.with_alpha(bloom_a),
        );
        canvas.radial_glow(
            [cx + rect[2] * 0.18, cy],
            rect[2].max(rect[3]) * 0.65,
            PEARL_AQUA.with_alpha(bloom_a.saturating_sub(10)),
        );
        if focused {
            canvas.focus_glow(rect, radius, 9.0, aura.palette.focus_halo.with_alpha(158));
        }
    }

    let border_col = if focused {
        aura.palette.focus_halo
    } else if aura.state.recording.active {
        aura.theme.rose_danger.with_alpha(190)
    } else {
        ui_kit::lerp_color(
            aura.theme.border_strong,
            PEARL_VIOLET.with_alpha(190),
            hover_t,
        )
    };

    ui_kit::glass_panel(
        canvas,
        rect,
        radius,
        aura.theme.capsule_top,
        aura.theme.capsule_bot,
        border_col,
        aura.theme.specular_alpha,
        if canvas.is_gpu() {
            aura.theme.shadow
        } else {
            Color::TRANSPARENT
        },
    );

    if hover_t < 0.25 {
        // Resting frosted iridescent pearl orb: subtle health ring + crisp Selkies glyph (or REC dot).
        let ring_r = (rect[3] * 0.5 - 2.0).max(8.0);
        let ring_track = if aura.theme.dark {
            Color::rgba(255, 255, 255, 28)
        } else {
            Color::rgba(20, 30, 52, 26)
        };
        let health_frac = if aura.state.recording.active {
            1.0
        } else if matches!(aura.state.snapshot.status, ConnectionStatus::Connected) {
            0.88
        } else {
            0.35
        };
        canvas.arc_ring(
            [cx, cy],
            ring_r,
            2.0,
            health_frac,
            ring_track,
            status_col,
            if aura.state.recording.active {
                PEARL_ROSE
            } else {
                PEARL_AQUA
            },
        );

        if aura.state.recording.active {
            let pulse = if canvas.is_gpu() {
                0.7 + 0.3 * (aura.state.motion.pulse_secs * 4.5).sin().abs()
            } else {
                1.0
            };
            let dot_r = (rect[3] * 0.19).clamp(4.0, 7.0) * pulse;
            if canvas.is_gpu() {
                canvas.radial_glow(
                    [cx, cy],
                    dot_r * 2.5,
                    aura.theme.rose_danger.with_alpha(140),
                );
            }
            canvas.circle([cx, cy], dot_r, aura.theme.rose_danger);
        } else {
            let icon_sz = (rect[3] * 0.50).clamp(11.0, 20.0);
            canvas.icon(rect, icon_sz, icon::MONITOR, fg);
        }
    } else {
        // Expanded pearl glass capsule ("Selkies · 60 fps").
        let dot_sz = (rect[3] - 12.0).clamp(16.0, 22.0);
        let dot_rect = [
            rect[0] + 8.0,
            rect[1] + (rect[3] - dot_sz) * 0.5,
            dot_sz,
            dot_sz,
        ];
        if aura.state.recording.active {
            let r_center = [dot_rect[0] + dot_sz * 0.5, dot_rect[1] + dot_sz * 0.5];
            canvas.circle(r_center, 5.0, aura.theme.rose_danger);
        } else {
            ui_kit::draw_selkies_mark(canvas, dot_rect, PEARL_ROSE, PEARL_AQUA, PEARL_INK);
        }

        let tx = dot_rect[0] + dot_sz + 7.0;
        let tw = (rect[0] + rect[2] - tx - 10.0).max(12.0);
        let font_sz = if aura.metrics.touch { 12.0 } else { 11.0 };
        let fitted = canvas.fit_text_face(Face::MonoBold, font_sz, &label, tw);
        let _ = canvas.text_clipped_face(
            [tx, rect[1] + 2.0, tw, rect[3] - 4.0],
            font_sz,
            Face::MonoBold,
            fg,
            TextAlign::Left,
            &fitted,
        );
    }

    canvas.tag_element(
        "activator",
        ElementRole::Button,
        &label,
        rect,
        focused,
        true,
        Some(fg),
        Some(bg_solid),
    );
    canvas.end_region();
}

/// Draws the Tier-1 Spatial Bento Capsule for desktop, handheld, and tablet viewports.
fn draw_tier1_desktop_capsule(canvas: &mut Canvas, aura: &AuraCtx<'_>, rect: [f32; 4]) {
    let touch = aura.metrics.touch;
    let glass_bg = aura.theme.capsule_bg_solid(aura.palette.bg_canvas);

    draw_capsule_shell(canvas, aura, rect, 22.0);

    let pad_x = if rect[2] < 680.0 { 12.0 } else { 18.0 };
    let pad_y = 12.0;
    let inner_x = rect[0] + pad_x;
    let inner_w = (rect[2] - pad_x * 2.0).max(200.0);
    let bottom = rect[1] + rect[3] - pad_y;
    let mut y = rect[1] + pad_y;

    // 1. Header Chrome Region (Selkies brand lockup + Tune Manually CTA + Close).
    let hdr_h = if touch { TOUCH_HIT_PX } else { 44.0 };
    let chrome_rect = [
        rect[0],
        rect[1],
        rect[2],
        (pad_y + hdr_h + 10.0).min(rect[3]),
    ];
    canvas.begin_region(RegionKind::Chrome, "Selkies Capsule Header", chrome_rect);
    draw_desktop_header(canvas, aura, glass_bg, [inner_x, y, inner_w, hdr_h]);
    y += hdr_h + 8.0;
    canvas.hairline_h(rect[0] + 1.0, y, rect[2] - 2.0, aura.theme.border);
    y += 8.0;
    canvas.end_region();

    let content_h = (bottom - y).max(0.0);
    if content_h < 48.0 {
        return;
    }
    canvas.begin_region(
        RegionKind::Content,
        "Selkies Spatial Bento",
        [inner_x, y, inner_w, content_h],
    );

    let ctx = conditional_ctx(aura.state);
    let tight_w = inner_w < 680.0;

    // 2. Hero Health Card.
    let hero_h = if touch && tight_w {
        118.0
    } else if touch {
        76.0
    } else {
        80.0
    };
    if y + hero_h <= bottom {
        draw_hero_health_card(
            canvas,
            aura,
            &ctx,
            glass_bg,
            [inner_x, y, inner_w, hero_h],
            touch && tight_w,
        );
        y += hero_h + 10.0;
    }

    // 3. Experience Profiles (file-driven preset cards).
    if !aura.state.presets.presets.is_empty() {
        let kicker_h = 15.0;
        let presets: Vec<&QualityPreset> = aura.state.presets.presets.iter().take(4).collect();
        let active_tag = active_preset_kicker_tag(aura.state);
        let card_h = if touch {
            if tight_w { 88.0 } else { 106.0 }
        } else {
            114.0
        };
        if y + kicker_h + 5.0 + card_h <= bottom {
            ui_kit::section_kicker(
                canvas,
                [inner_x, y, inner_w, kicker_h],
                "EXPERIENCE PROFILES",
                active_tag
                    .as_deref()
                    .map(|tag| (tag, aura.theme.accent_ink)),
                aura.theme.kicker,
            );
            y += kicker_h + 5.0;

            let cols = presets.len().max(1);
            let card_w = (inner_w - GAP * ((cols - 1) as f32)) / (cols as f32);
            for (idx, preset) in presets.iter().enumerate() {
                let cx = inner_x + (idx as f32) * (card_w + GAP);
                draw_vertical_preset_card(
                    canvas,
                    aura,
                    glass_bg,
                    preset,
                    idx,
                    [cx, y, card_w, card_h],
                );
            }
            y += card_h + 10.0;
        }
    }

    // 4. Quick Controls (3-column bento on desktop, 2-column touch-safe layout on narrow tablet).
    let kicker_h = 15.0;
    let show_shells_inline = aura.state.shell_policy.can_switch() && !touch && !tight_w;
    let show_shells_row = aura.state.shell_policy.can_switch() && !show_shells_inline;
    let bento_h = if touch {
        152.0
    } else if show_shells_inline {
        146.0
    } else {
        136.0
    };
    if y + kicker_h + 5.0 + bento_h <= bottom {
        ui_kit::section_kicker(
            canvas,
            [inner_x, y, inner_w, kicker_h],
            "QUICK CONTROLS",
            None,
            aura.theme.kicker,
        );
        y += kicker_h + 5.0;

        if tight_w && touch {
            let col_w = (inner_w - GAP) * 0.5;
            draw_audio_bento_card(canvas, aura, &ctx, glass_bg, [inner_x, y, col_w, bento_h]);
            draw_capture_and_theme_compact_card(
                canvas,
                aura,
                glass_bg,
                [inner_x + col_w + GAP, y, col_w, bento_h],
            );
        } else {
            let col_w = (inner_w - GAP * 2.0) / 3.0;
            draw_audio_bento_card(canvas, aura, &ctx, glass_bg, [inner_x, y, col_w, bento_h]);
            draw_display_capture_bento_card(
                canvas,
                aura,
                &ctx,
                glass_bg,
                [inner_x + col_w + GAP, y, col_w, bento_h],
            );
            draw_glass_theme_bento_card(
                canvas,
                aura,
                glass_bg,
                [inner_x + (col_w + GAP) * 2.0, y, col_w, bento_h],
                show_shells_inline,
            );
        }
        y += bento_h + 10.0;
    }

    // Dedicated policy-gated Theme Switcher strip on touch or narrow tablets.
    let shell_row_h = if touch { TOUCH_HIT_PX } else { 32.0 };
    if show_shells_row && y + shell_row_h <= bottom {
        draw_shell_switcher_strip(canvas, aura, glass_bg, [inner_x, y, inner_w, shell_row_h]);
        y += shell_row_h + 10.0;
    }

    // 5. Conditional Bottom Bento: REAL MPRIS Media ONLY when active; otherwise Gamepads & Tools.
    let dock_h = if touch { 52.0 } else { 54.0 };
    let mid_h = if touch { 74.0 } else { 76.0 };
    if y + mid_h + 10.0 + dock_h <= bottom {
        if aura.r.media
            && let Some(media) = aura.state.media_player.as_ref()
        {
            let left_w = (inner_w * 0.33).max(if touch { 204.0 } else { 200.0 });
            let right_w = (inner_w - left_w - GAP).max(200.0);
            draw_gamepad_quick_card(canvas, aura, glass_bg, [inner_x, y, left_w, mid_h]);
            draw_live_mpris_media_card(
                canvas,
                aura,
                glass_bg,
                media,
                [inner_x + left_w + GAP, y, right_w, mid_h],
            );
        } else {
            let left_w = (inner_w * 0.48).max(200.0);
            let right_w = (inner_w - left_w - GAP).max(200.0);
            draw_gamepad_quick_card(canvas, aura, glass_bg, [inner_x, y, left_w, mid_h]);
            draw_session_tools_card(
                canvas,
                aura,
                glass_bg,
                [inner_x + left_w + GAP, y, right_w, mid_h],
            );
        }
        y += mid_h + 10.0;
    }

    // 6. Workspace Dock (strictly gated on RenderableFlags & capabilities).
    if y + dock_h <= bottom {
        draw_workspace_dock_row(canvas, aura, glass_bg, [inner_x, y, inner_w, dock_h]);
    }

    canvas.end_region();
}

/// Draws the mobile portrait Tier-1 sheet with `>= 48` px touch targets inside safe insets.
fn draw_mobile_portrait_capsule(canvas: &mut Canvas, aura: &AuraCtx<'_>, rect: [f32; 4]) {
    let glass_bg = aura.theme.capsule_bg_solid(aura.palette.bg_canvas);
    draw_capsule_shell(canvas, aura, rect, 20.0);

    let pad = 12.0;
    let inner_x = rect[0] + pad;
    let inner_w = (rect[2] - pad * 2.0).max(200.0);
    let bottom = rect[1] + rect[3] - pad;
    let mut y = rect[1] + pad;

    let brand_h = 34.0;
    let act_h = TOUCH_HIT_PX;
    let chrome_h = pad + brand_h + 8.0 + act_h + 8.0;
    canvas.begin_region(
        RegionKind::Chrome,
        "Selkies Mobile Header",
        [rect[0], rect[1], rect[2], chrome_h.min(rect[3])],
    );
    draw_brand_lockup(canvas, aura, glass_bg, [inner_x, y, inner_w, brand_h], true);
    y += brand_h + 8.0;

    let close_w = TOUCH_HIT_PX;
    let tune_w = (inner_w - close_w - GAP).max(120.0);
    draw_pearl_cta_button(
        canvas,
        aura,
        [inner_x, y, tune_w, act_h],
        "drawer:toggle",
        "Tune Manually",
        aura.state.drawer_open,
    );
    draw_icon_close_button(
        canvas,
        aura,
        glass_bg,
        [inner_x + tune_w + GAP, y, close_w, act_h],
        "close_dashboard",
    );
    y += act_h + 8.0;
    canvas.hairline_h(rect[0] + 1.0, y, rect[2] - 2.0, aura.theme.border);
    y += 8.0;
    canvas.end_region();

    let content_h = (bottom - y).max(0.0);
    if content_h < TOUCH_HIT_PX {
        return;
    }
    canvas.begin_region(
        RegionKind::Content,
        "Selkies Mobile Bento",
        [inner_x, y, inner_w, content_h],
    );

    let ctx = conditional_ctx(aura.state);

    // 1. Stacked Hero Health Card.
    let hero_h = 114.0;
    if y + hero_h <= bottom {
        draw_hero_health_card(
            canvas,
            aura,
            &ctx,
            glass_bg,
            [inner_x, y, inner_w, hero_h],
            true,
        );
        y += hero_h + 8.0;
    }

    // 2. Experience Profiles (2x2 bento grid).
    if !aura.state.presets.presets.is_empty() {
        let kicker_h = 15.0;
        let presets: Vec<&QualityPreset> = aura.state.presets.presets.iter().take(4).collect();
        let active_tag = active_preset_kicker_tag(aura.state);
        let card_h = 94.0;
        let rows = presets.len().div_ceil(2);
        let grid_h = (rows as f32) * card_h + ((rows.saturating_sub(1)) as f32) * GAP;
        if y + kicker_h + 5.0 + grid_h <= bottom {
            ui_kit::section_kicker(
                canvas,
                [inner_x, y, inner_w, kicker_h],
                "EXPERIENCE PROFILES",
                active_tag
                    .as_deref()
                    .map(|tag| (tag, aura.theme.accent_ink)),
                aura.theme.kicker,
            );
            y += kicker_h + 5.0;

            let col_w = (inner_w - GAP) * 0.5;
            for (idx, preset) in presets.iter().enumerate() {
                let col = idx % 2;
                let row = idx / 2;
                let cx = inner_x + (col as f32) * (col_w + GAP);
                let cy = y + (row as f32) * (card_h + GAP);
                draw_vertical_preset_card(
                    canvas,
                    aura,
                    glass_bg,
                    preset,
                    idx,
                    [cx, cy, col_w, card_h],
                );
            }
            y += grid_h + 8.0;
        }
    }

    // 3. Draggable Audio Volume Strip.
    let audio_h = 52.0;
    if y + audio_h <= bottom {
        draw_compact_audio_strip(canvas, aura, &ctx, glass_bg, [inner_x, y, inner_w, audio_h]);
        y += audio_h + 8.0;
    }

    // 4. Direct 4-stop Translucency bar (`set:translucency:0..3`).
    if y + TOUCH_HIT_PX <= bottom {
        draw_translucency_stops_row(
            canvas,
            aura,
            glass_bg,
            [inner_x, y, inner_w, TOUCH_HIT_PX],
            TIGHT_GAP,
        );
        y += TOUCH_HIT_PX + 8.0;
    }

    // 5. Quick Actions Row (Theme, Stats HUD, Fullscreen, optional Recording).
    if y + TOUCH_HIT_PX <= bottom {
        let mut quick = Vec::new();
        quick.push(ChipSpec {
            id: "theme:toggle",
            role: ElementRole::Button,
            label: if aura.state.theme_dark {
                "Midnight".to_owned()
            } else {
                "Frost".to_owned()
            },
            icon_glyph: Some(if aura.state.theme_dark {
                icon::MOON
            } else {
                icon::SUN
            }),
            active: false,
            danger: false,
            dot_color: None,
        });
        if aura.r.stats {
            quick.push(ChipSpec {
                id: "stats_overlay:cycle",
                role: ElementRole::Button,
                label: stats_hud_short_label(aura.state.stats_overlay.mode).to_owned(),
                icon_glyph: Some(icon::ACTIVITY),
                active: aura.state.stats_overlay.mode != StatsOverlayMode::Off,
                danger: false,
                dot_color: None,
            });
        }
        if aura.r.fullscreen {
            let is_fs = aura.state.snapshot.display_mode == DisplayMode::Fullscreen;
            quick.push(ChipSpec {
                id: if is_fs {
                    "mode:windowed"
                } else {
                    "mode:fullscreen"
                },
                role: ElementRole::Chip,
                label: if is_fs {
                    "Window".to_owned()
                } else {
                    "Full".to_owned()
                },
                icon_glyph: Some(if is_fs {
                    icon::EXIT_FULLSCREEN
                } else {
                    icon::FULLSCREEN
                }),
                active: is_fs,
                danger: false,
                dot_color: None,
            });
        }
        if aura.r.recording {
            quick.push(ChipSpec {
                id: "recording:toggle",
                role: ElementRole::Toggle,
                label: if aura.state.recording.active {
                    "REC".to_owned()
                } else {
                    "Rec".to_owned()
                },
                icon_glyph: Some(icon::RECORD),
                active: aura.state.recording.active,
                danger: aura.state.recording.active,
                dot_color: None,
            });
        }
        draw_chip_row(
            canvas,
            aura,
            glass_bg,
            [inner_x, y, inner_w, TOUCH_HIT_PX],
            TIGHT_GAP,
            &quick,
        );
        y += TOUCH_HIT_PX + 8.0;
    }

    // 6. Optional policy-gated Theme Switcher row.
    if aura.state.shell_policy.can_switch() && y + TOUCH_HIT_PX <= bottom {
        draw_shell_switcher_strip(canvas, aura, glass_bg, [inner_x, y, inner_w, TOUCH_HIT_PX]);
        y += TOUCH_HIT_PX + 8.0;
    }

    // 7. Compact Workspace Dock row.
    if y + TOUCH_HIT_PX <= bottom {
        draw_compact_dock_row(canvas, aura, glass_bg, [inner_x, y, inner_w, TOUCH_HIT_PX]);
    }

    canvas.end_region();
}

/// Draws the compact landscape phone Tier-1 sheet (`844x390`, `touch = true`).
fn draw_mobile_landscape_capsule(canvas: &mut Canvas, aura: &AuraCtx<'_>, rect: [f32; 4]) {
    let glass_bg = aura.theme.capsule_bg_solid(aura.palette.bg_canvas);
    draw_capsule_shell(canvas, aura, rect, 18.0);

    let pad = 8.0;
    let inner_x = rect[0] + pad;
    let inner_w = (rect[2] - pad * 2.0).max(200.0);
    let bottom = rect[1] + rect[3] - pad;
    let mut y = rect[1] + pad;

    canvas.begin_region(
        RegionKind::Chrome,
        "Selkies Landscape Header",
        [
            rect[0],
            rect[1],
            rect[2],
            (pad + TOUCH_HIT_PX + 6.0).min(rect[3]),
        ],
    );
    let close_w = TOUCH_HIT_PX;
    let tune_w = 128.0;
    let theme_w = 82.0;
    let stats_w = if aura.r.stats { 88.0 } else { 0.0 };
    let extra = if stats_w > 0.0 {
        stats_w + TIGHT_GAP
    } else {
        0.0
    };
    let right_w = theme_w + extra + tune_w + close_w + TIGHT_GAP * 2.0;
    let brand_w = (inner_w - right_w - GAP).max(96.0);
    draw_brand_lockup(
        canvas,
        aura,
        glass_bg,
        [inner_x, y, brand_w, TOUCH_HIT_PX],
        true,
    );

    let mut bx = inner_x + inner_w - right_w;
    draw_glass_chip(
        canvas,
        aura,
        glass_bg,
        [bx, y, theme_w, TOUCH_HIT_PX],
        &ChipSpec {
            id: "theme:toggle",
            role: ElementRole::Button,
            label: if aura.state.theme_dark {
                "Dark".to_owned()
            } else {
                "Light".to_owned()
            },
            icon_glyph: Some(if aura.state.theme_dark {
                icon::MOON
            } else {
                icon::SUN
            }),
            active: false,
            danger: false,
            dot_color: None,
        },
    );
    bx += theme_w + TIGHT_GAP;
    if stats_w > 0.0 {
        draw_glass_chip(
            canvas,
            aura,
            glass_bg,
            [bx, y, stats_w, TOUCH_HIT_PX],
            &ChipSpec {
                id: "stats_overlay:cycle",
                role: ElementRole::Button,
                label: stats_hud_short_label(aura.state.stats_overlay.mode).to_owned(),
                icon_glyph: Some(icon::ACTIVITY),
                active: aura.state.stats_overlay.mode != StatsOverlayMode::Off,
                danger: false,
                dot_color: None,
            },
        );
        bx += stats_w + TIGHT_GAP;
    }
    draw_pearl_cta_button(
        canvas,
        aura,
        [bx, y, tune_w, TOUCH_HIT_PX],
        "drawer:toggle",
        "Tune Manually",
        aura.state.drawer_open,
    );
    bx += tune_w + TIGHT_GAP;
    draw_icon_close_button(
        canvas,
        aura,
        glass_bg,
        [bx, y, close_w, TOUCH_HIT_PX],
        "close_dashboard",
    );
    y += TOUCH_HIT_PX + 8.0;
    canvas.end_region();

    let content_h = (bottom - y).max(0.0);
    if content_h < TOUCH_HIT_PX {
        return;
    }
    canvas.begin_region(
        RegionKind::Content,
        "Selkies Landscape Bento",
        [inner_x, y, inner_w, content_h],
    );

    let ctx = conditional_ctx(aura.state);

    // Row 1: Compact Hero Health + Stream Toggles.
    let hero_h = 54.0;
    if y + hero_h <= bottom {
        draw_hero_health_card(
            canvas,
            aura,
            &ctx,
            glass_bg,
            [inner_x, y, inner_w, hero_h],
            false,
        );
        y += hero_h + 8.0;
    }

    // Row 2: 4 Presets inline.
    if !aura.state.presets.presets.is_empty() && y + 50.0 <= bottom {
        let presets: Vec<&QualityPreset> = aura.state.presets.presets.iter().take(4).collect();
        let cols = presets.len().max(1);
        let card_w = (inner_w - TIGHT_GAP * ((cols - 1) as f32)) / (cols as f32);
        for (idx, preset) in presets.iter().enumerate() {
            let cx = inner_x + (idx as f32) * (card_w + TIGHT_GAP);
            draw_compact_preset_pill(canvas, aura, glass_bg, preset, idx, [cx, y, card_w, 50.0]);
        }
        y += 50.0 + 8.0;
    }

    // Row 3: Direct 4-stop Translucency + optional Theme Switcher.
    if y + TOUCH_HIT_PX <= bottom {
        if aura.state.shell_policy.can_switch() {
            let trans_w = (inner_w * 0.48).max(216.0);
            let shell_w = (inner_w - trans_w - GAP).max(200.0);
            draw_translucency_stops_row(
                canvas,
                aura,
                glass_bg,
                [inner_x, y, trans_w, TOUCH_HIT_PX],
                4.0,
            );
            draw_shell_switcher_strip(
                canvas,
                aura,
                glass_bg,
                [inner_x + trans_w + GAP, y, shell_w, TOUCH_HIT_PX],
            );
        } else {
            let trans_w = (inner_w * 0.56).max(240.0);
            let mode_w = (inner_w - trans_w - GAP).max(160.0);
            draw_translucency_stops_row(
                canvas,
                aura,
                glass_bg,
                [inner_x, y, trans_w, TOUCH_HIT_PX],
                4.0,
            );
            draw_display_modes_strip(
                canvas,
                aura,
                glass_bg,
                [inner_x + trans_w + GAP, y, mode_w, TOUCH_HIT_PX],
            );
        }
        y += TOUCH_HIT_PX + 8.0;
    }

    // Row 4: Workspace Dock.
    if y + TOUCH_HIT_PX <= bottom {
        draw_workspace_dock_row(canvas, aura, glass_bg, [inner_x, y, inner_w, TOUCH_HIT_PX]);
    }

    canvas.end_region();
}

/// Paints the frosted glass outer capsule shell and iridescent GPU ambient glows.
fn draw_capsule_shell(canvas: &mut Canvas, aura: &AuraCtx<'_>, rect: [f32; 4], radius: f32) {
    if canvas.is_gpu() {
        let base_a = if aura.theme.dark { 36 } else { 22 };
        let glow_a = scale_u8(base_a, aura.open_t.clamp(0.15, 1.0));
        canvas.radial_glow(
            [rect[0] + rect[2] * 0.22, rect[1] + rect[3] * 0.14],
            rect[2] * 0.36,
            PEARL_VIOLET.with_alpha(glow_a),
        );
        canvas.radial_glow(
            [rect[0] + rect[2] * 0.80, rect[1] + rect[3] * 0.22],
            rect[2] * 0.32,
            PEARL_ROSE.with_alpha(glow_a),
        );
        canvas.radial_glow(
            [rect[0] + rect[2] * 0.55, rect[1] + rect[3] * 0.88],
            rect[2] * 0.30,
            PEARL_AQUA.with_alpha(glow_a.saturating_sub(8)),
        );
    }

    ui_kit::glass_panel(
        canvas,
        rect,
        radius,
        aura.theme.capsule_top,
        aura.theme.capsule_bot,
        aura.theme.border_strong,
        aura.theme.specular_alpha,
        if canvas.is_gpu() {
            aura.theme.shadow
        } else {
            Color::TRANSPARENT
        },
    );
}

/// Draws the desktop/tablet Tier-1 capsule header with Selkies brand mark, `state.app_title()`,
/// live `stream_info` subtitle, iridescent `Tune Manually` CTA, and Close button.
fn draw_desktop_header(canvas: &mut Canvas, aura: &AuraCtx<'_>, parent_bg: Color, rect: [f32; 4]) {
    let touch = aura.metrics.touch;
    let btn_h = if touch { TOUCH_HIT_PX } else { 34.0 };
    let btn_y = rect[1] + (rect[3] - btn_h) * 0.5;
    let close_w = if touch { TOUCH_HIT_PX } else { 34.0 };
    let tune_label = if aura.state.drawer_open {
        "Hide Controls"
    } else {
        "Tune Manually"
    };
    let tune_w = if touch { 148.0 } else { 132.0 };
    let right_w = tune_w + GAP + close_w;
    let brand_w = (rect[2] - right_w - 12.0).max(120.0);

    draw_brand_lockup(
        canvas,
        aura,
        parent_bg,
        [rect[0], rect[1], brand_w, rect[3]],
        false,
    );

    let tune_x = rect[0] + rect[2] - right_w;
    draw_pearl_cta_button(
        canvas,
        aura,
        [tune_x, btn_y, tune_w, btn_h],
        "drawer:toggle",
        tune_label,
        aura.state.drawer_open,
    );

    let close_x = tune_x + tune_w + GAP;
    draw_icon_close_button(
        canvas,
        aura,
        parent_bg,
        [close_x, btn_y, close_w, btn_h],
        "close_dashboard",
    );
}

/// Draws the iridescent Selkies mark, `state.app_title()`, and live session subtitle from
/// `state.stream_info`.
fn draw_brand_lockup(
    canvas: &mut Canvas,
    aura: &AuraCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
    compact: bool,
) {
    let emblem_sz = if compact { 30.0 } else { 34.0 };
    let emblem_y = rect[1] + (rect[3] - emblem_sz) * 0.5;
    let emblem_rect = [rect[0], emblem_y, emblem_sz, emblem_sz];
    ui_kit::draw_selkies_mark(canvas, emblem_rect, PEARL_ROSE, PEARL_AQUA, PEARL_INK);

    let tx = rect[0] + emblem_sz + 10.0;
    let tw = (rect[0] + rect[2] - tx).max(36.0);
    let fg_title = best_ink(parent_bg, aura.palette);
    let title = aura.state.app_title();

    let title_sz: f32 = if compact { 14.0 } else { 15.5 };
    let top_h = (title_sz + 4.0).min(rect[3] * 0.56);
    let top_y = rect[1] + if rect[3] >= 34.0 { 1.0 } else { 0.0 };
    let fit_title = canvas.fit_text_face(Face::Bold, title_sz, title, tw);
    let _ = canvas.text_clipped_face(
        [tx, top_y, tw, top_h],
        title_sz,
        Face::Bold,
        fg_title,
        TextAlign::Left,
        &fit_title,
    );

    // Live session subtitle derived directly from state.stream_info and transport.
    let sub_y = top_y + top_h + 1.0;
    let sub_h = (rect[1] + rect[3] - sub_y).max(0.0);
    if sub_h >= 11.0 {
        let sub_text = session_subtitle(aura.state, tw >= 220.0);
        let sub_sz = 10.5_f32.min(sub_h);
        let fit_sub = canvas.fit_text_face(Face::Mono, sub_sz, &sub_text, tw);
        let sub_fg = best_muted_ink(parent_bg, &aura.theme, aura.palette);
        let _ = canvas.text_clipped_face(
            [tx, sub_y, tw, sub_h],
            sub_sz,
            Face::Mono,
            sub_fg,
            TextAlign::Left,
            &fit_sub,
        );
    }

    canvas.tag_element(
        "selkies_title",
        ElementRole::Label,
        title,
        rect,
        false,
        false,
        Some(fg_title),
        Some(parent_bg),
    );
}

/// Draws the Hero Health Card with smooth [`Canvas::arc_ring`] FPS gauge, real connection status,
/// capability-gated stream toggle pills, and direct Stats HUD + Detailed Stats buttons.
fn draw_hero_health_card(
    canvas: &mut Canvas,
    aura: &AuraCtx<'_>,
    ctx: &ConditionalContext,
    parent_bg: Color,
    rect: [f32; 4],
    stacked: bool,
) {
    let card_bg = aura.theme.card_bg_solid(parent_bg);
    let fg = best_ink(card_bg, aura.palette);
    let muted = best_muted_ink(card_bg, &aura.theme, aura.palette);

    ui_kit::glass_panel(
        canvas,
        rect,
        16.0,
        aura.theme.card_top,
        aura.theme.card_bot,
        aura.theme.border,
        aura.theme.specular_alpha / 2,
        Color::TRANSPARENT,
    );

    let pad_x = if stacked { 10.0 } else { 14.0 };
    let pad_y = if rect[3] < 60.0 { 4.0 } else { 9.0 };
    let inner_x = rect[0] + pad_x;
    let inner_w = (rect[2] - pad_x * 2.0).max(120.0);

    let latest = aura.state.telemetry.latest();
    let fps = latest.map_or(aura.state.snapshot.telemetry.fps, |s| s.fps);
    let rtt = latest.map_or(aura.state.snapshot.telemetry.rtt_ms, |s| s.rtt_ms);
    let kbps = latest.map_or(aura.state.snapshot.telemetry.video_bitrate_kbps, |s| {
        s.video_bitrate_kbps
    });
    let mbps = (kbps as f32) / 1000.0;
    let ring_col = status_color(aura.state.snapshot.status, &aura.theme);
    let ring_end = if matches!(aura.state.snapshot.status, ConnectionStatus::Connected) {
        PEARL_AQUA
    } else {
        ring_col
    };
    let health_frac = if matches!(aura.state.snapshot.status, ConnectionStatus::Connected) {
        (fps / 60.0).clamp(0.18, 1.0)
    } else {
        0.2
    };

    let streams = stream_toggle_specs(aura.state, ctx, &aura.theme, aura.r);

    if stacked {
        let top_h = (rect[3] - TOUCH_HIT_PX - pad_y * 2.0 - 6.0).max(40.0);
        let ring_r = ((top_h - 4.0) * 0.5).clamp(16.0, 24.0);
        let ring_cx = inner_x + ring_r + 2.0;
        let ring_cy = rect[1] + pad_y + top_h * 0.5;
        draw_health_ring_with_fps(
            canvas,
            aura,
            [ring_cx, ring_cy],
            ring_r,
            health_frac,
            ring_col,
            ring_end,
            fps,
            fg,
        );

        let info_x = ring_cx + ring_r + 12.0;
        let info_w = (inner_x + inner_w - info_x).max(40.0);
        draw_health_copy(
            canvas,
            aura,
            ctx,
            [info_x, rect[1] + pad_y, info_w, top_h],
            ring_col,
            fps,
            rtt,
            mbps,
            fg,
            muted,
        );

        let pills_y = rect[1] + rect[3] - pad_y - TOUCH_HIT_PX;
        if !streams.is_empty() {
            draw_chip_row(
                canvas,
                aura,
                card_bg,
                [inner_x, pills_y, inner_w, TOUCH_HIT_PX],
                TIGHT_GAP,
                &streams,
            );
        }
    } else {
        let touch = aura.metrics.touch;
        let ring_r = if rect[3] < 60.0 {
            19.0
        } else if touch {
            24.0
        } else {
            26.0
        };
        let ring_cx = inner_x + ring_r + 2.0;
        let ring_cy = rect[1] + rect[3] * 0.5;
        draw_health_ring_with_fps(
            canvas,
            aura,
            [ring_cx, ring_cy],
            ring_r,
            health_frac,
            ring_col,
            ring_end,
            fps,
            fg,
        );

        let show_stats_row = !touch && rect[3] >= 74.0 && inner_w >= 580.0 && aura.r.stats;
        let pills_h = if touch { TOUCH_HIT_PX } else { 29.0 };
        let pills_w = if touch {
            (inner_w * 0.56).clamp(276.0, 460.0)
        } else {
            (inner_w * 0.49).clamp(300.0, 396.0)
        };
        let pills_x = inner_x + inner_w - pills_w;
        let info_x = ring_cx + ring_r + 14.0;
        let info_w = (pills_x - info_x - 10.0).max(80.0);
        draw_health_copy(
            canvas,
            aura,
            ctx,
            [info_x, rect[1] + pad_y, info_w, rect[3] - pad_y * 2.0],
            ring_col,
            fps,
            rtt,
            mbps,
            fg,
            muted,
        );

        if show_stats_row {
            let top_y = rect[1] + 9.0;
            if !streams.is_empty() {
                draw_chip_row(
                    canvas,
                    aura,
                    card_bg,
                    [pills_x, top_y, pills_w, pills_h],
                    TIGHT_GAP,
                    &streams,
                );
            }

            let stats_h = 26.0;
            let stats_y = rect[1] + rect[3] - 9.0 - stats_h;
            let stats_btns = [
                ChipSpec {
                    id: "stats_overlay:cycle",
                    role: ElementRole::Button,
                    label: stats_hud_label(aura.state.stats_overlay.mode).to_owned(),
                    icon_glyph: Some(icon::ACTIVITY),
                    active: aura.state.stats_overlay.mode != StatsOverlayMode::Off,
                    danger: false,
                    dot_color: None,
                },
                ChipSpec {
                    id: "modal:diagnostics",
                    role: ElementRole::Button,
                    label: "Detailed Stats".to_owned(),
                    icon_glyph: Some(icon::CPU),
                    active: false,
                    danger: false,
                    dot_color: None,
                },
            ];
            draw_chip_row(
                canvas,
                aura,
                card_bg,
                [pills_x, stats_y, pills_w, stats_h],
                TIGHT_GAP,
                &stats_btns,
            );
        } else if !streams.is_empty() {
            let pills_y = rect[1] + (rect[3] - pills_h) * 0.5;
            draw_chip_row(
                canvas,
                aura,
                card_bg,
                [pills_x, pills_y, pills_w, pills_h],
                TIGHT_GAP,
                &streams,
            );
        }
    }

    canvas.tag_element(
        "selkies_health_ring",
        ElementRole::Chart,
        &format!("{fps:.0} FPS {rtt:.0} ms"),
        [rect[0], rect[1], 140.0_f32.min(rect[2]), rect[3]],
        false,
        false,
        Some(fg),
        Some(card_bg),
    );
}

/// Draws the antialiased circular FPS health ring and centered bold FPS numeral.
#[expect(
    clippy::too_many_arguments,
    reason = "internal helper groups circular gauge geometry, angular gradient colors, and FPS readout"
)]
fn draw_health_ring_with_fps(
    canvas: &mut Canvas,
    aura: &AuraCtx<'_>,
    center: [f32; 2],
    radius: f32,
    frac: f32,
    start_col: Color,
    end_col: Color,
    fps: f32,
    fg: Color,
) {
    if canvas.is_gpu() {
        canvas.radial_glow(center, radius * 1.45, start_col.with_alpha(52));
    }
    let track = if aura.theme.dark {
        Color::rgba(255, 255, 255, 24)
    } else {
        Color::rgba(20, 30, 52, 26)
    };
    canvas.arc_ring(center, radius, 4.5, frac, track, start_col, end_col);

    let fps_str = format!("{fps:.0}");
    let sz = (radius * 0.56).clamp(11.0, 14.0);
    let inner_box = [
        center[0] - radius * 0.72,
        center[1] - sz * 0.6,
        radius * 1.44,
        sz * 1.2,
    ];
    let fitted = canvas.fit_text_face(Face::MonoBold, sz, &fps_str, inner_box[2]);
    let _ = canvas.text_clipped_face(
        inner_box,
        sz,
        Face::MonoBold,
        fg,
        TextAlign::Center,
        &fitted,
    );
}

/// Draws the connection quality headline and live stream metadata line.
#[expect(
    clippy::too_many_arguments,
    reason = "internal helper formats connection health headline and live telemetry readout"
)]
fn draw_health_copy(
    canvas: &mut Canvas,
    aura: &AuraCtx<'_>,
    ctx: &ConditionalContext,
    rect: [f32; 4],
    dot_col: Color,
    fps: f32,
    rtt: f32,
    mbps: f32,
    fg: Color,
    muted: Color,
) {
    let headline = connection_headline(aura.state, fps);
    let title_sz: f32 = if rect[3] < 44.0 { 13.0 } else { 15.0 };
    let title_h = (title_sz + 4.0).min(rect[3] * 0.56);
    let top_y = rect[1] + ((rect[3] - (title_h + 16.0)) * 0.5).max(0.0);

    let dot_r = 4.0;
    let dot_cx = rect[0] + dot_r;
    let dot_cy = top_y + title_h * 0.5;
    if canvas.is_gpu() {
        canvas.radial_glow([dot_cx, dot_cy], 10.0, dot_col.with_alpha(115));
    }
    canvas.circle([dot_cx, dot_cy], dot_r, dot_col);

    let text_x = rect[0] + dot_r * 2.0 + 7.0;
    let text_w = (rect[0] + rect[2] - text_x).max(20.0);
    let fit_title = canvas.fit_text_face(Face::Bold, title_sz, headline, text_w);
    let _ = canvas.text_clipped_face(
        [text_x, top_y, text_w, title_h],
        title_sz,
        Face::Bold,
        fg,
        TextAlign::Left,
        &fit_title,
    );

    let sub_y = top_y + title_h + 2.0;
    let sub_h = (rect[1] + rect[3] - sub_y).max(0.0);
    if sub_h >= 11.0 {
        let sub_sz = 11.0_f32.min(sub_h);
        let codec_tag = active_encoder_badge(aura.state, ctx);
        let meta = if rect[2] >= 210.0 {
            format!("{fps:.0} fps · {rtt:.0} ms · {mbps:.1} Mbps · {codec_tag}")
        } else {
            format!("{fps:.0} fps · {rtt:.0} ms · {mbps:.1}M")
        };
        let fit_meta = canvas.fit_text_face(Face::Mono, sub_sz, &meta, rect[2]);
        let _ = canvas.text_clipped_face(
            [rect[0], sub_y, rect[2], sub_h],
            sub_sz,
            Face::Mono,
            muted,
            TextAlign::Left,
            &fit_meta,
        );
    }
}

/// Draws one vertical Experience Profile bento card with icon square, bold label, summary, and
/// technical spec footer.
fn draw_vertical_preset_card(
    canvas: &mut Canvas,
    aura: &AuraCtx<'_>,
    parent_bg: Color,
    preset: &QualityPreset,
    idx: usize,
    rect: [f32; 4],
) {
    let id = format!("preset:{}", preset.id);
    let active = aura.state.active_preset_id.as_deref() == Some(preset.id.as_str());
    let focused = aura.focused_id == Some(id.as_str());
    let hover_t = aura.hover_t(canvas, &id);

    let (base_top, base_bot) = if active {
        (
            aura.theme.chip_active_top.blend_over(aura.theme.card_top),
            aura.theme.chip_active_bot.blend_over(aura.theme.card_bot),
        )
    } else {
        (aura.theme.card_top, aura.theme.card_bot)
    };
    let top_fill = ui_kit::lerp_color(
        base_top,
        aura.theme.chip_active_top.blend_over(base_top),
        hover_t * 0.55,
    );
    let bot_fill = ui_kit::lerp_color(
        base_bot,
        aura.theme.chip_active_bot.blend_over(base_bot),
        hover_t * 0.55,
    );
    let bg_solid = top_fill.lerp(bot_fill, 0.5).blend_over(parent_bg);
    let fg = best_ink(bg_solid, aura.palette);
    let muted = best_muted_ink(bg_solid, &aura.theme, aura.palette);

    if canvas.is_gpu() {
        if active || hover_t > 0.02 {
            let glow_a = scale_u8(52, if active { 0.85 } else { hover_t * 0.7 });
            canvas.radial_glow(
                [rect[0] + rect[2] * 0.5, rect[1] + rect[3] * 0.35],
                rect[2] * 0.62,
                PEARL_VIOLET.with_alpha(glow_a),
            );
        }
        if focused {
            canvas.focus_glow(rect, 14.0, 9.0, aura.palette.focus_halo.with_alpha(150));
        }
    }

    let border = if focused {
        aura.palette.focus_halo
    } else if active {
        aura.theme.active_border
    } else {
        ui_kit::lerp_color(aura.theme.border, aura.theme.active_border, hover_t * 0.7)
    };
    ui_kit::glass_panel(
        canvas,
        rect,
        14.0,
        top_fill,
        bot_fill,
        border,
        if active {
            aura.theme.specular_alpha
        } else {
            aura.theme.specular_alpha / 2
        },
        Color::TRANSPARENT,
    );
    if focused || active {
        canvas.outline(rect, 14.0, if focused { 2.0 } else { 1.5 }, border);
    }

    let pad = if rect[3] < 102.0 { 8.0 } else { 10.0 };
    let ix = rect[0] + pad;
    let iw = (rect[2] - pad * 2.0).max(20.0);
    let mut cy = rect[1] + pad;

    let ico_sz = if rect[3] < 102.0 { 22.0 } else { 26.0 };
    let ico_rect = [ix, cy, ico_sz, ico_sz];
    let glyph = preset_icon(preset, idx);
    if active {
        canvas.grad_h(ico_rect, 8.0, PEARL_ROSE, PEARL_AQUA);
        canvas.icon(ico_rect, ico_sz * 0.58, glyph, PEARL_INK);
    } else {
        canvas.rounded_rect(ico_rect, 8.0, aura.theme.chip_bg);
        canvas.outline(ico_rect, 8.0, 1.0, aura.theme.border);
        canvas.icon(ico_rect, ico_sz * 0.56, glyph, fg);
    }
    cy += ico_sz + 6.0;

    let name_sz = if rect[3] < 102.0 { 12.0 } else { 13.0 };
    let name_h = name_sz + 3.0;
    let fit_name = canvas.fit_text_face(Face::Bold, name_sz, &preset.label, iw);
    let _ = canvas.text_clipped_face(
        [ix, cy, iw, name_h],
        name_sz,
        Face::Bold,
        fg,
        TextAlign::Left,
        &fit_name,
    );
    cy += name_h + 2.0;

    let spec_sz = 10.0;
    let spec_h = 13.0;
    let spec_y = rect[1] + rect[3] - pad - spec_h;
    let spec_text = preset_spec_footer(preset);
    let spec_col = if active && aura.theme.accent_ink.contrast_ratio(bg_solid) >= 4.5 {
        aura.theme.accent_ink
    } else {
        muted
    };
    let fit_spec = canvas.fit_text_face(Face::Mono, spec_sz, &spec_text, iw);
    let _ = canvas.text_clipped_face(
        [ix, spec_y, iw, spec_h],
        spec_sz,
        Face::Mono,
        spec_col,
        TextAlign::Left,
        &fit_spec,
    );

    let summary_avail = spec_y - cy - 2.0;
    if summary_avail >= 12.0 {
        let sum_sz = 10.5;
        let line_h: f32 = 13.0;
        let clean_sum = clean_preset_summary(&preset.summary);
        if summary_avail >= line_h * 2.0 {
            let (l1, l2) = wrap_two_lines(canvas, Face::Regular, sum_sz, &clean_sum, iw);
            let _ = canvas.text_clipped_face(
                [ix, cy, iw, line_h],
                sum_sz,
                Face::Regular,
                muted,
                TextAlign::Left,
                &l1,
            );
            if let Some(second) = l2 {
                let _ = canvas.text_clipped_face(
                    [ix, cy + line_h, iw, line_h],
                    sum_sz,
                    Face::Regular,
                    muted,
                    TextAlign::Left,
                    &second,
                );
            }
        } else {
            let single = canvas.fit_text_face(Face::Regular, sum_sz, &clean_sum, iw);
            let _ = canvas.text_clipped_face(
                [ix, cy, iw, line_h.min(summary_avail)],
                sum_sz,
                Face::Regular,
                muted,
                TextAlign::Left,
                &single,
            );
        }
    }

    canvas.tag_element(
        &id,
        ElementRole::Card,
        &preset.label,
        rect,
        focused,
        true,
        Some(fg),
        Some(bg_solid),
    );
}

/// Draws a compact horizontal preset pill for short landscape mobile viewports.
fn draw_compact_preset_pill(
    canvas: &mut Canvas,
    aura: &AuraCtx<'_>,
    parent_bg: Color,
    preset: &QualityPreset,
    idx: usize,
    rect: [f32; 4],
) {
    let id = format!("preset:{}", preset.id);
    let active = aura.state.active_preset_id.as_deref() == Some(preset.id.as_str());
    let focused = aura.focused_id == Some(id.as_str());
    let (top_fill, bot_fill) = if active {
        (
            aura.theme.chip_active_top.blend_over(aura.theme.card_top),
            aura.theme.chip_active_bot.blend_over(aura.theme.card_bot),
        )
    } else {
        (aura.theme.card_top, aura.theme.card_bot)
    };
    let bg_solid = top_fill.lerp(bot_fill, 0.5).blend_over(parent_bg);
    let fg = best_ink(bg_solid, aura.palette);
    let muted = best_muted_ink(bg_solid, &aura.theme, aura.palette);

    if canvas.is_gpu() && focused {
        canvas.focus_glow(rect, 12.0, 8.0, aura.palette.focus_halo.with_alpha(150));
    }
    let border = if focused {
        aura.palette.focus_halo
    } else if active {
        aura.theme.active_border
    } else {
        aura.theme.border
    };
    ui_kit::glass_panel(
        canvas,
        rect,
        12.0,
        top_fill,
        bot_fill,
        border,
        aura.theme.specular_alpha / 2,
        Color::TRANSPARENT,
    );

    let ico_sz = 24.0;
    let ico_rect = [
        rect[0] + 8.0,
        rect[1] + (rect[3] - ico_sz) * 0.5,
        ico_sz,
        ico_sz,
    ];
    let glyph = preset_icon(preset, idx);
    if active {
        canvas.grad_h(ico_rect, 7.0, PEARL_ROSE, PEARL_AQUA);
        canvas.icon(ico_rect, 14.0, glyph, PEARL_INK);
    } else {
        canvas.rounded_rect(ico_rect, 7.0, aura.theme.chip_bg);
        canvas.icon(ico_rect, 14.0, glyph, fg);
    }

    let tx = ico_rect[0] + ico_sz + 8.0;
    let tw = (rect[0] + rect[2] - tx - 8.0).max(20.0);
    let fit_name = canvas.fit_text_face(Face::Bold, 12.0, &preset.label, tw);
    let _ = canvas.text_clipped_face(
        [tx, rect[1] + 8.0, tw, 16.0],
        12.0,
        Face::Bold,
        fg,
        TextAlign::Left,
        &fit_name,
    );
    let spec = preset_spec_footer(preset);
    let fit_spec = canvas.fit_text_face(Face::Mono, 9.5, &spec, tw);
    let _ = canvas.text_clipped_face(
        [tx, rect[1] + 27.0, tw, 13.0],
        9.5,
        Face::Mono,
        muted,
        TextAlign::Left,
        &fit_spec,
    );

    canvas.tag_element(
        &id,
        ElementRole::Card,
        &preset.label,
        rect,
        focused,
        true,
        Some(fg),
        Some(bg_solid),
    );
}

/// Draws Quick Controls Card 1 (`Audio & Devices`): draggable `control:audio.volume` slider,
/// real audio output/input dropdown triggers (`dropdown:open:audio_output` /
/// `dropdown:open:audio_input`), and desktop Mic / Webcam quick toggles.
fn draw_audio_bento_card(
    canvas: &mut Canvas,
    aura: &AuraCtx<'_>,
    ctx: &ConditionalContext,
    parent_bg: Color,
    rect: [f32; 4],
) {
    let card_bg = aura.theme.card_bg_solid(parent_bg);
    let fg = best_ink(card_bg, aura.palette);
    let muted = best_muted_ink(card_bg, &aura.theme, aura.palette);
    ui_kit::glass_panel(
        canvas,
        rect,
        14.0,
        aura.theme.card_top,
        aura.theme.card_bot,
        aura.theme.border,
        aura.theme.specular_alpha / 2,
        Color::TRANSPARENT,
    );

    let pad = 10.0;
    let ix = rect[0] + pad;
    let iw = (rect[2] - pad * 2.0).max(40.0);
    let bottom = rect[1] + rect[3] - pad;
    let touch = aura.metrics.touch;

    let audio_on = setting_bool(aura.state, ctx, "audio_enabled", true);
    let vol_frac = widgets::slider_fraction_for_setting("audio_volume", aura.state);
    let vol_pct = (vol_frac * 100.0).round();
    let vol_label = if audio_on {
        format!("{vol_pct:.0}%")
    } else {
        "Muted".to_owned()
    };

    let hdr_h = 16.0;
    let val_w = 48.0;
    let fit_title = canvas.fit_text_face(Face::Bold, 12.5, "Audio & Devices", iw - val_w - 4.0);
    let _ = canvas.text_clipped_face(
        [ix, rect[1] + pad, iw - val_w - 4.0, hdr_h],
        12.5,
        Face::Bold,
        fg,
        TextAlign::Left,
        &fit_title,
    );
    let fit_val = canvas.fit_text_face(Face::Mono, 11.0, &vol_label, val_w);
    let _ = canvas.text_clipped_face(
        [ix + iw - val_w, rect[1] + pad, val_w, hdr_h],
        11.0,
        Face::Mono,
        muted,
        TextAlign::Right,
        &fit_val,
    );

    let mut cy = rect[1] + pad + hdr_h + 6.0;

    // Draggable Volume slider (`control:audio.volume`).
    let slider_hit_h = if touch { TOUCH_HIT_PX } else { 28.0 };
    let slider_hit = [ix, cy, iw, slider_hit_h];
    let slider_focused = aura.focused_id == Some("control:audio.volume");
    if slider_focused {
        if canvas.is_gpu() {
            canvas.focus_glow(
                slider_hit,
                10.0,
                7.0,
                aura.palette.focus_halo.with_alpha(140),
            );
        }
        canvas.outline(slider_hit, 10.0, 1.5, aura.palette.focus_halo);
    }

    let ico_sz = 24.0;
    let ico_rect = [ix + 2.0, cy + (slider_hit_h - ico_sz) * 0.5, ico_sz, ico_sz];
    canvas.rounded_rect(ico_rect, 7.0, aura.theme.chip_bg);
    canvas.icon(
        ico_rect,
        14.0,
        if audio_on {
            icon::SPEAKER
        } else {
            icon::SPEAKER_SLASH
        },
        if audio_on { fg } else { muted },
    );

    let bar_x = ico_rect[0] + ico_sz + 8.0;
    let bar_w = (ix + iw - bar_x - 4.0).max(24.0);
    let bar_h = 18.0;
    let bar_y = cy + (slider_hit_h - bar_h) * 0.5;
    ui_kit::slider_bar(
        canvas,
        [bar_x, bar_y, bar_w, bar_h],
        if audio_on { vol_frac } else { 0.0 },
        PEARL_ROSE,
        PEARL_VIOLET,
        aura.theme.recessed,
        Color::WHITE,
        slider_focused,
    );
    canvas.tag_element(
        "control:audio.volume",
        ElementRole::Slider,
        "Volume",
        slider_hit,
        slider_focused,
        true,
        Some(fg),
        Some(card_bg),
    );
    cy += slider_hit_h + 6.0;

    // Audio Output & Input device dropdown triggers.
    let btn_h = if touch { TOUCH_HIT_PX } else { 28.0 };
    if cy + btn_h <= bottom + 2.0 {
        let out_lbl = short_audio_device_label(
            &aura.state.audio_devices.outputs,
            &aura.state.audio_devices.selected_output,
            "Speaker",
        );
        let in_lbl = short_audio_device_label(
            &aura.state.audio_devices.inputs,
            &aura.state.audio_devices.selected_input,
            "Mic In",
        );
        let devices = [
            ChipSpec {
                id: "dropdown:open:audio_output",
                role: ElementRole::Button,
                label: out_lbl,
                icon_glyph: Some(icon::SPEAKER),
                active: aura
                    .state
                    .open_dropdown
                    .as_ref()
                    .is_some_and(|d| d.setting_key == "audio_output"),
                danger: false,
                dot_color: None,
            },
            ChipSpec {
                id: "dropdown:open:audio_input",
                role: ElementRole::Button,
                label: in_lbl,
                icon_glyph: Some(icon::MIC),
                active: aura
                    .state
                    .open_dropdown
                    .as_ref()
                    .is_some_and(|d| d.setting_key == "audio_input"),
                danger: false,
                dot_color: None,
            },
        ];
        draw_chip_row(
            canvas,
            aura,
            card_bg,
            [ix, cy, iw, btn_h],
            TIGHT_GAP,
            &devices,
        );
        cy += btn_h + 6.0;
    }

    // Desktop quick Mic / Webcam toggles (strictly gated on RenderableFlags).
    if !touch && !aura.r.is_secondary_display && cy + btn_h <= bottom + 2.0 {
        let mut pills = Vec::new();
        if aura.r.microphone_toggle {
            let mic_on = setting_bool(aura.state, ctx, "microphone_enabled", false);
            pills.push(ChipSpec {
                id: "control:audio.microphone_toggle",
                role: ElementRole::Toggle,
                label: if mic_on {
                    "Mic On".to_owned()
                } else {
                    "Mic Off".to_owned()
                },
                icon_glyph: Some(if mic_on { icon::MIC } else { icon::MIC_SLASH }),
                active: mic_on,
                danger: false,
                dot_color: None,
            });
        }
        if aura.r.webcam_toggle {
            let cam_on = setting_bool(aura.state, ctx, "webcam_enabled", false);
            pills.push(ChipSpec {
                id: "control:media.webcam_toggle",
                role: ElementRole::Toggle,
                label: if cam_on {
                    "Webcam On".to_owned()
                } else {
                    "Webcam Off".to_owned()
                },
                icon_glyph: Some(icon::CAMERA),
                active: cam_on,
                danger: false,
                dot_color: None,
            });
        }
        if !pills.is_empty() {
            draw_chip_row(
                canvas,
                aura,
                card_bg,
                [ix, cy, iw, btn_h],
                TIGHT_GAP,
                &pills,
            );
        }
    }
}

/// Draws a single compact draggable audio volume slider strip for mobile portrait screens.
fn draw_compact_audio_strip(
    canvas: &mut Canvas,
    aura: &AuraCtx<'_>,
    ctx: &ConditionalContext,
    parent_bg: Color,
    rect: [f32; 4],
) {
    let card_bg = aura.theme.card_bg_solid(parent_bg);
    let fg = best_ink(card_bg, aura.palette);
    let muted = best_muted_ink(card_bg, &aura.theme, aura.palette);
    let focused = aura.focused_id == Some("control:audio.volume");

    if canvas.is_gpu() && focused {
        canvas.focus_glow(rect, 12.0, 7.0, aura.palette.focus_halo.with_alpha(140));
    }
    ui_kit::glass_panel(
        canvas,
        rect,
        12.0,
        aura.theme.card_top,
        aura.theme.card_bot,
        if focused {
            aura.palette.focus_halo
        } else {
            aura.theme.border
        },
        aura.theme.specular_alpha / 2,
        Color::TRANSPARENT,
    );

    let audio_on = setting_bool(aura.state, ctx, "audio_enabled", true);
    let vol_frac = widgets::slider_fraction_for_setting("audio_volume", aura.state);
    let vol_pct = (vol_frac * 100.0).round();
    let ico_rect = [rect[0] + 10.0, rect[1] + (rect[3] - 28.0) * 0.5, 28.0, 28.0];
    canvas.rounded_rect(ico_rect, 8.0, aura.theme.chip_bg);
    canvas.icon(
        ico_rect,
        15.0,
        if audio_on {
            icon::SPEAKER
        } else {
            icon::SPEAKER_SLASH
        },
        if audio_on { fg } else { muted },
    );

    let val_w = 42.0;
    let val_x = rect[0] + rect[2] - 10.0 - val_w;
    let val_str = if audio_on {
        format!("{vol_pct:.0}%")
    } else {
        "Mute".to_owned()
    };
    let fit_val = canvas.fit_text_face(Face::Mono, 11.0, &val_str, val_w);
    let _ = canvas.text_clipped_face(
        [val_x, rect[1] + (rect[3] - 16.0) * 0.5, val_w, 16.0],
        11.0,
        Face::Mono,
        muted,
        TextAlign::Right,
        &fit_val,
    );

    let bar_x = ico_rect[0] + 36.0;
    let bar_w = (val_x - bar_x - 8.0).max(32.0);
    ui_kit::slider_bar(
        canvas,
        [bar_x, rect[1] + (rect[3] - 20.0) * 0.5, bar_w, 20.0],
        if audio_on { vol_frac } else { 0.0 },
        PEARL_ROSE,
        PEARL_VIOLET,
        aura.theme.recessed,
        Color::WHITE,
        focused,
    );
    canvas.tag_element(
        "control:audio.volume",
        ElementRole::Slider,
        "Volume",
        rect,
        focused,
        true,
        Some(fg),
        Some(card_bg),
    );
}

/// Draws Quick Controls Card 2 (`Display & Capture`): Windowed/Fullscreen, capability-gated
/// Seamless, Gaming Mode, Add Display (`display2:open_picker`), and strictly gated Recording.
fn draw_display_capture_bento_card(
    canvas: &mut Canvas,
    aura: &AuraCtx<'_>,
    ctx: &ConditionalContext,
    parent_bg: Color,
    rect: [f32; 4],
) {
    let card_bg = aura.theme.card_bg_solid(parent_bg);
    let fg = best_ink(card_bg, aura.palette);
    let muted = best_muted_ink(card_bg, &aura.theme, aura.palette);
    ui_kit::glass_panel(
        canvas,
        rect,
        14.0,
        aura.theme.card_top,
        aura.theme.card_bot,
        aura.theme.border,
        aura.theme.specular_alpha / 2,
        Color::TRANSPARENT,
    );

    let pad = 10.0;
    let ix = rect[0] + pad;
    let iw = (rect[2] - pad * 2.0).max(40.0);
    let bottom = rect[1] + rect[3] - pad;
    let touch = aura.metrics.touch;
    let hdr_h = 16.0;

    let status_txt = if aura.state.recording.active {
        "REC"
    } else {
        match aura.state.snapshot.display_mode {
            DisplayMode::Windowed => "Window",
            DisplayMode::Fullscreen => "Full",
            DisplayMode::Seamless => "Seamless",
        }
    };
    let status_w = 56.0;
    let fit_title =
        canvas.fit_text_face(Face::Bold, 12.5, "Display & Capture", iw - status_w - 4.0);
    let _ = canvas.text_clipped_face(
        [ix, rect[1] + pad, iw - status_w - 4.0, hdr_h],
        12.5,
        Face::Bold,
        fg,
        TextAlign::Left,
        &fit_title,
    );
    let status_col = if aura.state.recording.active {
        aura.theme.rose_danger
    } else {
        muted
    };
    let fit_st = canvas.fit_text_face(Face::Mono, 10.5, status_txt, status_w);
    let _ = canvas.text_clipped_face(
        [ix + iw - status_w, rect[1] + pad, status_w, hdr_h],
        10.5,
        Face::Mono,
        status_col,
        TextAlign::Right,
        &fit_st,
    );

    let mut cy = rect[1] + pad + hdr_h + 6.0;
    let row_h = if touch { TOUCH_HIT_PX } else { 28.0 };

    // Row 1: Display modes (Windowed, Fullscreen when r.fullscreen, Seamless when supported).
    let mut row1 = vec![ChipSpec {
        id: "mode:windowed",
        role: ElementRole::Chip,
        label: aura.translator.tl("display.windowed"),
        icon_glyph: None,
        active: aura.state.snapshot.display_mode == DisplayMode::Windowed,
        danger: false,
        dot_color: None,
    }];
    if aura.r.fullscreen {
        row1.push(ChipSpec {
            id: "mode:fullscreen",
            role: ElementRole::Chip,
            label: aura.translator.tl("display.fullscreen"),
            icon_glyph: None,
            active: aura.state.snapshot.display_mode == DisplayMode::Fullscreen,
            danger: false,
            dot_color: None,
        });
    }
    if aura.state.snapshot.capabilities.supports_seamless && !touch {
        row1.push(ChipSpec {
            id: "mode:seamless",
            role: ElementRole::Chip,
            label: "Seamless".to_owned(),
            icon_glyph: None,
            active: aura.state.snapshot.display_mode == DisplayMode::Seamless,
            danger: false,
            dot_color: None,
        });
    }
    if cy + row_h <= bottom + 2.0 {
        draw_chip_row(canvas, aura, card_bg, [ix, cy, iw, row_h], TIGHT_GAP, &row1);
        cy += row_h + 6.0;
    }

    // Row 2: Gaming Mode (when r.gaming_mode) + Add Display (when !secondary && r.second_screen).
    let mut row2 = Vec::new();
    if aura.r.gaming_mode {
        let gaming_on = setting_bool(aura.state, ctx, "input.gaming_mode", false);
        row2.push(ChipSpec {
            id: "control:input.gaming_mode",
            role: ElementRole::Toggle,
            label: "Gaming".to_owned(),
            icon_glyph: Some(icon::GAMEPAD),
            active: gaming_on,
            danger: false,
            dot_color: None,
        });
    }
    if !aura.r.is_secondary_display && aura.r.second_screen {
        row2.push(ChipSpec {
            id: "display2:open_picker",
            role: ElementRole::Button,
            label: "Add Display".to_owned(),
            icon_glyph: Some(icon::MONITOR),
            active: aura.state.screen_placement.open,
            danger: false,
            dot_color: None,
        });
    }
    if aura.r.recording && (touch || row2.is_empty()) {
        row2.push(recording_chip(aura, muted));
    }
    if !row2.is_empty() && cy + row_h <= bottom + 2.0 {
        draw_chip_row(canvas, aura, card_bg, [ix, cy, iw, row_h], TIGHT_GAP, &row2);
        cy += row_h + 6.0;
    }

    // Row 3 (desktop): Recording (ONLY when r.recording) or DPI quick trigger when recording off.
    if !touch && cy + row_h <= bottom + 2.0 {
        let mut row3 = Vec::new();
        if aura.r.recording && !row2.iter().any(|c| c.id == "recording:toggle") {
            row3.push(recording_chip(aura, muted));
        }
        if aura.state.is_setting_visible("scaling_dpi") && row3.len() < 2 {
            let dpi = setting_f32(aura.state, ctx, "scaling_dpi", 96.0);
            let pct = ((dpi / 96.0) * 100.0).round();
            row3.push(ChipSpec {
                id: "dropdown:open:scaling_dpi",
                role: ElementRole::Button,
                label: format!("Scale {pct:.0}%"),
                icon_glyph: Some(icon::SLIDERS),
                active: aura
                    .state
                    .open_dropdown
                    .as_ref()
                    .is_some_and(|d| d.setting_key == "scaling_dpi"),
                danger: false,
                dot_color: None,
            });
        }
        if !row3.is_empty() {
            draw_chip_row(canvas, aura, card_bg, [ix, cy, iw, row_h], TIGHT_GAP, &row3);
        }
    }
}

/// Builds the recording toggle chip specification (caller must gate on `aura.r.recording`).
fn recording_chip(aura: &AuraCtx<'_>, muted: Color) -> ChipSpec<'static> {
    ChipSpec {
        id: "recording:toggle",
        role: ElementRole::Toggle,
        label: if aura.state.recording.active {
            "Stop REC".to_owned()
        } else {
            "Record".to_owned()
        },
        icon_glyph: None,
        active: aura.state.recording.active,
        danger: aura.state.recording.active,
        dot_color: Some(if aura.state.recording.active {
            aura.theme.rose_danger
        } else {
            muted
        }),
    }
}

/// Draws a combined Display & Glass card when narrow touch tablet splits Quick Controls into two
/// columns so every touch button stays `>= 48` px wide.
fn draw_capture_and_theme_compact_card(
    canvas: &mut Canvas,
    aura: &AuraCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
) {
    let card_bg = aura.theme.card_bg_solid(parent_bg);
    let fg = best_ink(card_bg, aura.palette);
    ui_kit::glass_panel(
        canvas,
        rect,
        14.0,
        aura.theme.card_top,
        aura.theme.card_bot,
        aura.theme.border,
        aura.theme.specular_alpha / 2,
        Color::TRANSPARENT,
    );

    let pad = 10.0;
    let ix = rect[0] + pad;
    let iw = (rect[2] - pad * 2.0).max(40.0);
    let hdr_h = 16.0;
    let fit_title = canvas.fit_text_face(Face::Bold, 12.5, "Display & Glass", iw);
    let _ = canvas.text_clipped_face(
        [ix, rect[1] + pad, iw, hdr_h],
        12.5,
        Face::Bold,
        fg,
        TextAlign::Left,
        &fit_title,
    );

    let r1_y = rect[1] + pad + hdr_h + 6.0;
    let mut row1 = vec![ChipSpec {
        id: "theme:toggle",
        role: ElementRole::Button,
        label: if aura.state.theme_dark {
            "Midnight".to_owned()
        } else {
            "Frost".to_owned()
        },
        icon_glyph: Some(if aura.state.theme_dark {
            icon::MOON
        } else {
            icon::SUN
        }),
        active: false,
        danger: false,
        dot_color: None,
    }];
    if aura.r.fullscreen {
        let is_fs = aura.state.snapshot.display_mode == DisplayMode::Fullscreen;
        row1.push(ChipSpec {
            id: if is_fs {
                "mode:windowed"
            } else {
                "mode:fullscreen"
            },
            role: ElementRole::Chip,
            label: if is_fs {
                "Window".to_owned()
            } else {
                "Full".to_owned()
            },
            icon_glyph: None,
            active: is_fs,
            danger: false,
            dot_color: None,
        });
    }
    if aura.r.recording {
        row1.push(ChipSpec {
            id: "recording:toggle",
            role: ElementRole::Toggle,
            label: if aura.state.recording.active {
                "REC".to_owned()
            } else {
                "Rec".to_owned()
            },
            icon_glyph: Some(icon::RECORD),
            active: aura.state.recording.active,
            danger: aura.state.recording.active,
            dot_color: None,
        });
    }
    draw_chip_row(
        canvas,
        aura,
        card_bg,
        [ix, r1_y, iw, TOUCH_HIT_PX],
        TIGHT_GAP,
        &row1,
    );

    let r2_y = r1_y + TOUCH_HIT_PX + 6.0;
    if r2_y + TOUCH_HIT_PX <= rect[1] + rect[3] - pad + 2.0 {
        draw_translucency_stops_row(canvas, aura, card_bg, [ix, r2_y, iw, TOUCH_HIT_PX], 4.0);
    }
}

/// Draws Quick Controls Card 3 (`Glass & Theme`): Midnight Glass / Daylight Frost toggle, direct
/// 4-stop Translucency buttons (`set:translucency:0..3`), direct 3-stop Stats Overlay buttons
/// (`set:stats_overlay:0..2`), and policy-gated Theme Switcher (`shell:*`).
fn draw_glass_theme_bento_card(
    canvas: &mut Canvas,
    aura: &AuraCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
    show_shells_inline: bool,
) {
    let card_bg = aura.theme.card_bg_solid(parent_bg);
    let fg = best_ink(card_bg, aura.palette);
    ui_kit::glass_panel(
        canvas,
        rect,
        14.0,
        aura.theme.card_top,
        aura.theme.card_bot,
        aura.theme.border,
        aura.theme.specular_alpha / 2,
        Color::TRANSPARENT,
    );

    let pad = 10.0;
    let ix = rect[0] + pad;
    let iw = (rect[2] - pad * 2.0).max(40.0);
    let bottom = rect[1] + rect[3] - pad;
    let touch = aura.metrics.touch;

    if touch {
        let hdr_h = 16.0;
        let fit_title = canvas.fit_text_face(Face::Bold, 12.5, "Glass & Theme", iw);
        let _ = canvas.text_clipped_face(
            [ix, rect[1] + pad, iw, hdr_h],
            12.5,
            Face::Bold,
            fg,
            TextAlign::Left,
            &fit_title,
        );
        let theme_y = rect[1] + pad + hdr_h + 6.0;
        draw_glass_chip(
            canvas,
            aura,
            card_bg,
            [ix, theme_y, iw, TOUCH_HIT_PX],
            &ChipSpec {
                id: "theme:toggle",
                role: ElementRole::Button,
                label: if aura.state.theme_dark {
                    "Midnight Glass".to_owned()
                } else {
                    "Daylight Frost".to_owned()
                },
                icon_glyph: Some(if aura.state.theme_dark {
                    icon::MOON
                } else {
                    icon::SUN
                }),
                active: false,
                danger: false,
                dot_color: None,
            },
        );
        let seg_y = theme_y + TOUCH_HIT_PX + 6.0;
        if seg_y + TOUCH_HIT_PX <= bottom + 2.0 {
            draw_translucency_stops_row(canvas, aura, card_bg, [ix, seg_y, iw, TOUCH_HIT_PX], 4.0);
        }
        return;
    }

    // Desktop Row 1: Title + Midnight Glass / Daylight Frost toggle.
    let theme_h = 24.0;
    let theme_w = 122.0_f32.min(iw * 0.56);
    let title_w = (iw - theme_w - 6.0).max(40.0);
    let fit_title = canvas.fit_text_face(Face::Bold, 12.5, "Glass & Theme", title_w);
    let _ = canvas.text_clipped_face(
        [ix, rect[1] + pad, title_w, theme_h],
        12.5,
        Face::Bold,
        fg,
        TextAlign::Left,
        &fit_title,
    );
    draw_glass_chip(
        canvas,
        aura,
        card_bg,
        [ix + iw - theme_w, rect[1] + pad, theme_w, theme_h],
        &ChipSpec {
            id: "theme:toggle",
            role: ElementRole::Button,
            label: if aura.state.theme_dark {
                "Midnight Glass".to_owned()
            } else {
                "Daylight Frost".to_owned()
            },
            icon_glyph: Some(if aura.state.theme_dark {
                icon::MOON
            } else {
                icon::SUN
            }),
            active: false,
            danger: false,
            dot_color: None,
        },
    );

    let mut cy = rect[1] + pad + theme_h + 6.0;

    // Row 2: Direct 4-stop Translucency buttons (`set:translucency:0..3`).
    let row_h = 26.0;
    if cy + row_h <= bottom + 2.0 {
        draw_translucency_stops_row(canvas, aura, card_bg, [ix, cy, iw, row_h], 4.0);
        cy += row_h + 6.0;
    }

    // Row 3: Direct 3-stop Floating Stats Overlay buttons (`set:stats_overlay:0..2`).
    if aura.r.stats && cy + row_h <= bottom + 2.0 {
        draw_stats_overlay_stops_row(canvas, aura, card_bg, [ix, cy, iw, row_h], 4.0);
        cy += row_h + 6.0;
    }

    // Row 4: Policy-gated Theme Switcher (`shell:*`).
    if show_shells_inline {
        let sh_h = (bottom - cy).clamp(24.0, 26.0);
        if cy + sh_h <= bottom + 2.0 {
            draw_shell_switcher_strip(canvas, aura, card_bg, [ix, cy, iw, sh_h]);
        }
    }
}

/// Draws four direct Translucency stop buttons (`set:translucency:0..3`: Solid | Light | Frosted
/// | Crystal) with zero blind cycling.
fn draw_translucency_stops_row(
    canvas: &mut Canvas,
    aura: &AuraCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
    gap: f32,
) {
    let active_idx = usize::from(translucency_tier(aura.state.translucency).level());
    let stops = [
        ("set:translucency:0", "Solid"),
        ("set:translucency:1", "Light"),
        ("set:translucency:2", "Frosted"),
        ("set:translucency:3", "Crystal"),
    ];
    let items: Vec<ChipSpec> = stops
        .iter()
        .enumerate()
        .map(|(idx, (id, label))| ChipSpec {
            id,
            role: ElementRole::Chip,
            label: (*label).to_owned(),
            icon_glyph: None,
            active: idx == active_idx,
            danger: false,
            dot_color: None,
        })
        .collect();
    draw_chip_row(canvas, aura, parent_bg, rect, gap, &items);
}

/// Draws three direct Floating Stats Overlay stop buttons (`set:stats_overlay:0..2`).
fn draw_stats_overlay_stops_row(
    canvas: &mut Canvas,
    aura: &AuraCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
    gap: f32,
) {
    let active_mode = aura.state.stats_overlay.mode;
    let items = [
        ChipSpec {
            id: "set:stats_overlay:0",
            role: ElementRole::Chip,
            label: "HUD Off".to_owned(),
            icon_glyph: None,
            active: active_mode == StatsOverlayMode::Off,
            danger: false,
            dot_color: None,
        },
        ChipSpec {
            id: "set:stats_overlay:1",
            role: ElementRole::Chip,
            label: "HUD Strip".to_owned(),
            icon_glyph: None,
            active: active_mode == StatsOverlayMode::CompactStrip,
            danger: false,
            dot_color: None,
        },
        ChipSpec {
            id: "set:stats_overlay:2",
            role: ElementRole::Chip,
            label: "HUD Full".to_owned(),
            icon_glyph: None,
            active: active_mode == StatsOverlayMode::FullPanel,
            danger: false,
            dot_color: None,
        },
    ];
    draw_chip_row(canvas, aura, parent_bg, rect, gap, &items);
}

/// Draws the policy-gated Theme Switcher strip (`shell:*`), ONLY invoked when
/// `state.shell_policy.can_switch()` is `true`.
fn draw_shell_switcher_strip(
    canvas: &mut Canvas,
    aura: &AuraCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
) {
    let policy = aura.state.shell_policy.normalized();
    let compact = rect[2] < 280.0;
    let items: Vec<ChipSpec> = policy
        .allowed
        .iter()
        .map(|&shell| ChipSpec {
            id: shell_button_id(shell),
            role: ElementRole::Chip,
            label: if compact {
                shell_short_name(shell).to_owned()
            } else {
                shell_display_name(shell, aura.translator)
            },
            icon_glyph: None,
            active: aura.state.active_shell == shell,
            danger: false,
            dot_color: None,
        })
        .collect();
    draw_chip_row(canvas, aura, parent_bg, rect, 4.0, &items);
}

/// Draws a single row of display mode chips (`Windowed`, optional `Fullscreen`, optional
/// `Seamless`).
fn draw_display_modes_strip(
    canvas: &mut Canvas,
    aura: &AuraCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
) {
    let mut modes = vec![ChipSpec {
        id: "mode:windowed",
        role: ElementRole::Chip,
        label: aura.translator.tl("display.windowed"),
        icon_glyph: None,
        active: aura.state.snapshot.display_mode == DisplayMode::Windowed,
        danger: false,
        dot_color: None,
    }];
    if aura.r.fullscreen {
        modes.push(ChipSpec {
            id: "mode:fullscreen",
            role: ElementRole::Chip,
            label: aura.translator.tl("display.fullscreen"),
            icon_glyph: None,
            active: aura.state.snapshot.display_mode == DisplayMode::Fullscreen,
            danger: false,
            dot_color: None,
        });
    }
    if aura.state.snapshot.capabilities.supports_seamless {
        modes.push(ChipSpec {
            id: "mode:seamless",
            role: ElementRole::Chip,
            label: "Seamless".to_owned(),
            icon_glyph: None,
            active: aura.state.snapshot.display_mode == DisplayMode::Seamless,
            danger: false,
            dot_color: None,
        });
    }
    draw_chip_row(canvas, aura, parent_bg, rect, TIGHT_GAP, &modes);
}

/// Draws the bottom-left Gamepads & Input bento card wired to live `state.live_gamepads`,
/// `gamepad:touch_toggle`, `gamepad:rumble_toggle`, and optional `control:input.soft_keys`.
fn draw_gamepad_quick_card(
    canvas: &mut Canvas,
    aura: &AuraCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
) {
    let card_bg = aura.theme.card_bg_solid(parent_bg);
    let fg = best_ink(card_bg, aura.palette);
    let muted = best_muted_ink(card_bg, &aura.theme, aura.palette);
    ui_kit::glass_panel(
        canvas,
        rect,
        14.0,
        aura.theme.card_top,
        aura.theme.card_bot,
        aura.theme.border,
        aura.theme.specular_alpha / 2,
        Color::TRANSPARENT,
    );

    let pad = 10.0;
    let ix = rect[0] + pad;
    let iw = (rect[2] - pad * 2.0).max(40.0);
    let touch = aura.metrics.touch;
    let hdr_h = if touch { 14.0 } else { 18.0 };

    let pad_count = aura.state.live_gamepads.len();
    let pad_status = if pad_count == 0 {
        "No Pads".to_owned()
    } else if pad_count == 1 {
        "1 Pad".to_owned()
    } else {
        format!("{pad_count} Pads")
    };
    let st_w = 58.0;
    let fit_t = canvas.fit_text_face(Face::Bold, 12.0, "Gamepads & Input", iw - st_w - 4.0);
    let _ = canvas.text_clipped_face(
        [ix, rect[1] + pad - 2.0, iw - st_w - 4.0, hdr_h],
        12.0,
        Face::Bold,
        fg,
        TextAlign::Left,
        &fit_t,
    );
    let fit_s = canvas.fit_text_face(Face::Mono, 10.0, &pad_status, st_w);
    let _ = canvas.text_clipped_face(
        [ix + iw - st_w, rect[1] + pad - 2.0, st_w, hdr_h],
        10.0,
        Face::Mono,
        if pad_count > 0 {
            aura.theme.emerald
        } else {
            muted
        },
        TextAlign::Right,
        &fit_s,
    );

    let btn_h = if touch { TOUCH_HIT_PX } else { 32.0 };
    let btn_y = rect[1] + rect[3] - pad - btn_h + if touch { 4.0 } else { 0.0 };
    let mut buttons = vec![
        ChipSpec {
            id: "gamepad:touch_toggle",
            role: ElementRole::Toggle,
            label: "Touch Pad".to_owned(),
            icon_glyph: Some(icon::GAMEPAD),
            active: aura.state.touch_gamepad_open,
            danger: false,
            dot_color: None,
        },
        ChipSpec {
            id: "gamepad:rumble_toggle",
            role: ElementRole::Toggle,
            label: "Rumble".to_owned(),
            icon_glyph: Some(icon::ACTIVITY),
            active: aura.state.gamepad_rumble,
            danger: false,
            dot_color: None,
        },
    ];
    if aura.r.soft_buttons && iw >= 270.0 && !touch {
        buttons.push(ChipSpec {
            id: "control:input.soft_keys",
            role: ElementRole::Button,
            label: "Soft Keys".to_owned(),
            icon_glyph: Some(icon::KEYBOARD),
            active: false,
            danger: false,
            dot_color: None,
        });
    }
    draw_chip_row(
        canvas,
        aura,
        card_bg,
        [ix, btn_y, iw, btn_h],
        TIGHT_GAP,
        &buttons,
    );
}

/// Draws the bottom-right Session Tools & Pipeline card shown ONLY when no remote MPRIS media
/// player is active, reclaiming that vertical space for real Selkies tools.
fn draw_session_tools_card(
    canvas: &mut Canvas,
    aura: &AuraCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
) {
    let card_bg = aura.theme.card_bg_solid(parent_bg);
    let fg = best_ink(card_bg, aura.palette);
    let muted = best_muted_ink(card_bg, &aura.theme, aura.palette);
    ui_kit::glass_panel(
        canvas,
        rect,
        14.0,
        aura.theme.card_top,
        aura.theme.card_bot,
        aura.theme.border,
        aura.theme.specular_alpha / 2,
        Color::TRANSPARENT,
    );

    let pad = 10.0;
    let ix = rect[0] + pad;
    let iw = (rect[2] - pad * 2.0).max(40.0);
    let touch = aura.metrics.touch;
    let hdr_h = if touch { 14.0 } else { 18.0 };

    let res_tag = if !aura.state.stream_info.resolution_label.is_empty() {
        aura.state.stream_info.resolution_label.clone()
    } else if aura.state.snapshot.telemetry.width > 0 && aura.state.snapshot.telemetry.height > 0 {
        format!(
            "{}x{}",
            aura.state.snapshot.telemetry.width, aura.state.snapshot.telemetry.height
        )
    } else {
        "Live Session".to_owned()
    };
    let tag_w = 110.0_f32.min(iw * 0.48);
    let fit_t = canvas.fit_text_face(Face::Bold, 12.0, "Quick Tools", iw - tag_w - 4.0);
    let _ = canvas.text_clipped_face(
        [ix, rect[1] + pad - 2.0, iw - tag_w - 4.0, hdr_h],
        12.0,
        Face::Bold,
        fg,
        TextAlign::Left,
        &fit_t,
    );
    let fit_res = canvas.fit_text_face(Face::Mono, 10.0, &res_tag, tag_w);
    let _ = canvas.text_clipped_face(
        [ix + iw - tag_w, rect[1] + pad - 2.0, tag_w, hdr_h],
        10.0,
        Face::Mono,
        muted,
        TextAlign::Right,
        &fit_res,
    );

    let btn_h = if touch { TOUCH_HIT_PX } else { 32.0 };
    let btn_y = rect[1] + rect[3] - pad - btn_h + if touch { 4.0 } else { 0.0 };
    let mut actions = vec![
        ChipSpec {
            id: "modal:palette",
            role: ElementRole::Button,
            label: "Search".to_owned(),
            icon_glyph: Some(icon::SEARCH),
            active: false,
            danger: false,
            dot_color: None,
        },
        ChipSpec {
            id: "modal:presets",
            role: ElementRole::Button,
            label: "Presets".to_owned(),
            icon_glyph: Some(icon::SPARKLE),
            active: false,
            danger: false,
            dot_color: None,
        },
    ];
    if aura.state.is_setting_visible("manual_resolution") && iw >= 260.0 && !touch {
        actions.push(ChipSpec {
            id: "dropdown:open:resolution",
            role: ElementRole::Button,
            label: "Resolution".to_owned(),
            icon_glyph: Some(icon::MONITOR),
            active: aura
                .state
                .open_dropdown
                .as_ref()
                .is_some_and(|d| d.setting_key == "resolution"),
            danger: false,
            dot_color: None,
        });
    }
    draw_chip_row(
        canvas,
        aura,
        card_bg,
        [ix, btn_y, iw, btn_h],
        TIGHT_GAP,
        &actions,
    );
}

/// Draws the REAL MPRIS Now Playing card ONLY when `state.media_player` is `Some(media)`.
///
/// Wired directly to `media:previous`, `media:play`/`media:pause`, `media:next`, and live track
/// title, artist, and playback position.
fn draw_live_mpris_media_card(
    canvas: &mut Canvas,
    aura: &AuraCtx<'_>,
    parent_bg: Color,
    media: &MediaPlayerInfo,
    rect: [f32; 4],
) {
    let card_bg = aura.theme.card_bg_solid(parent_bg);
    let fg = best_ink(card_bg, aura.palette);
    let muted = best_muted_ink(card_bg, &aura.theme, aura.palette);
    ui_kit::glass_panel(
        canvas,
        rect,
        14.0,
        aura.theme.card_top,
        aura.theme.card_bot,
        aura.theme.border,
        aura.theme.specular_alpha / 2,
        Color::TRANSPARENT,
    );

    let pad = 10.0;
    let touch = aura.metrics.touch;
    let btn_sz = if touch { TOUCH_HIT_PX } else { 30.0 };
    let ctrl_w = btn_sz * 3.0 + TIGHT_GAP * 2.0;
    let top_h = if touch { TOUCH_HIT_PX } else { 36.0 };
    let top_y = rect[1] + if touch { (rect[3] - top_h) * 0.5 } else { pad };

    let is_playing = media.state.eq_ignore_ascii_case("playing");
    let art_sz = 34.0;
    let art_rect = [
        rect[0] + pad,
        top_y + (top_h - art_sz) * 0.5,
        art_sz,
        art_sz,
    ];
    if canvas.is_gpu() {
        canvas.radial_glow(
            [art_rect[0] + art_sz * 0.5, art_rect[1] + art_sz * 0.5],
            art_sz * 0.85,
            PEARL_VIOLET.with_alpha(64),
        );
    }
    canvas.grad_v(art_rect, 9.0, PEARL_VIOLET, PEARL_AQUA);
    canvas.icon(
        art_rect,
        16.0,
        if is_playing { icon::PAUSE } else { icon::PLAY },
        PEARL_INK,
    );

    let info_x = art_rect[0] + art_sz + 10.0;
    let ctrl_x = rect[0] + rect[2] - pad - ctrl_w;
    let info_w = (ctrl_x - info_x - 10.0).max(40.0);
    let title = if media.title.trim().is_empty() {
        "Media Playing"
    } else {
        media.title.trim()
    };
    let artist = if !media.artist.trim().is_empty() {
        media.artist.trim()
    } else if !media.album.trim().is_empty() {
        media.album.trim()
    } else if is_playing {
        "Playing"
    } else {
        "Paused"
    };

    let fit_track = canvas.fit_text_face(Face::Bold, 12.5, title, info_w);
    let _ = canvas.text_clipped_face(
        [info_x, top_y + 1.0, info_w, 16.0],
        12.5,
        Face::Bold,
        fg,
        TextAlign::Left,
        &fit_track,
    );
    let fit_artist = canvas.fit_text_face(Face::Regular, 10.5, artist, info_w);
    let _ = canvas.text_clipped_face(
        [info_x, top_y + 19.0, info_w, 14.0],
        10.5,
        Face::Regular,
        muted,
        TextAlign::Left,
        &fit_artist,
    );

    let btn_y = top_y + (top_h - btn_sz) * 0.5;
    let play_id = if is_playing {
        "media:pause"
    } else {
        "media:play"
    };
    let play_glyph = if is_playing { icon::PAUSE } else { icon::PLAY };
    let play_label = if is_playing { "Pause" } else { "Play" };
    let ctrls = [
        ("media:previous", icon::SKIP_BACK, false, "Previous"),
        (play_id, play_glyph, true, play_label),
        ("media:next", icon::SKIP_FWD, false, "Next"),
    ];
    for (idx, (id, glyph, primary, label)) in ctrls.iter().enumerate() {
        let bx = ctrl_x + (idx as f32) * (btn_sz + TIGHT_GAP);
        let b_rect = [bx, btn_y, btn_sz, btn_sz];
        let focused = aura.focused_id == Some(*id);
        if canvas.is_gpu() && focused {
            canvas.focus_glow(b_rect, 10.0, 7.0, aura.palette.focus_halo.with_alpha(150));
        }
        let (icon_ink, bg_solid) = if *primary {
            canvas.grad_h(b_rect, 10.0, PEARL_ROSE, PEARL_VIOLET);
            if focused {
                canvas.outline(b_rect, 10.0, 2.0, aura.palette.focus_halo);
            }
            (PEARL_INK, PEARL_ROSE.lerp(PEARL_VIOLET, 0.5))
        } else {
            let fill = aura.theme.chip_bg;
            canvas.rounded_rect(b_rect, 10.0, fill);
            canvas.outline(
                b_rect,
                10.0,
                if focused { 2.0 } else { 1.0 },
                if focused {
                    aura.palette.focus_halo
                } else {
                    aura.theme.border
                },
            );
            let solid = fill.blend_over(card_bg);
            (best_ink(solid, aura.palette), solid)
        };
        canvas.icon(b_rect, 14.0, glyph, icon_ink);
        canvas.tag_element(
            id,
            ElementRole::Button,
            label,
            b_rect,
            focused,
            true,
            Some(icon_ink),
            Some(bg_solid),
        );
    }

    // Real playback progress bar on desktop.
    if !touch && rect[3] >= 68.0 {
        let bar_y = rect[1] + rect[3] - 18.0;
        let time_w = 34.0;
        let bar_x = rect[0] + pad + time_w + 4.0;
        let bar_w = (rect[2] - pad * 2.0 - time_w * 2.0 - 8.0).max(40.0);
        let pos_txt = format_mm_ss(media.position_secs);
        let len_txt = if media.length_secs > 0.0 {
            format_mm_ss(media.length_secs)
        } else {
            "LIVE".to_owned()
        };
        let frac = widgets::slider_fraction_for_setting("media_seek", aura.state);

        let _ = canvas.text_clipped_face(
            [rect[0] + pad, bar_y - 1.0, time_w, 12.0],
            9.5,
            Face::Mono,
            muted,
            TextAlign::Left,
            &pos_txt,
        );
        let seek_rect = [bar_x, bar_y - 3.0, bar_w, 16.0];
        let seek_focused = aura.focused_id == Some("slider:media_seek");
        ui_kit::slider_bar(
            canvas,
            seek_rect,
            frac,
            PEARL_ROSE,
            PEARL_VIOLET,
            aura.theme.recessed,
            Color::WHITE,
            seek_focused,
        );
        if media.can_seek && media.length_secs > 0.0 {
            canvas.tag_element(
                "slider:media_seek",
                ElementRole::Slider,
                "Media Seek",
                seek_rect,
                seek_focused,
                true,
                Some(fg),
                Some(card_bg),
            );
        }
        let _ = canvas.text_clipped_face(
            [rect[0] + rect[2] - pad - time_w, bar_y - 1.0, time_w, 12.0],
            9.5,
            Face::Mono,
            muted,
            TextAlign::Right,
            &len_txt,
        );
    }
}

/// Builds the capability- and `RenderableFlags`-gated Workspace Dock tile list.
fn build_workspace_dock_items(aura: &AuraCtx<'_>, narrow: bool) -> Vec<DockSpec> {
    let mut items = Vec::new();
    if aura.r.files {
        items.push(DockSpec {
            id: "files:open",
            label: aura.translator.tl("sections.files.title"),
            glyph: icon::FOLDER,
            danger: false,
        });
    }
    if aura.r.apps {
        items.push(DockSpec {
            id: "apps:open",
            label: aura.translator.tl("sections.apps.title"),
            glyph: icon::GRID,
            danger: false,
        });
    }
    if aura.r.clipboard {
        items.push(DockSpec {
            id: "clipboard:copy_local",
            label: "Clipboard".to_owned(),
            glyph: icon::CLIPBOARD,
            danger: false,
        });
    }
    if aura.r.sharing {
        items.push(DockSpec {
            id: "share:copy:shared",
            label: "Share".to_owned(),
            glyph: icon::SHARE,
            danger: false,
        });
    }
    if aura.r.pelorus {
        items.push(DockSpec {
            id: "modal:pelorus",
            label: aura.translator.tl("pelorus.title"),
            glyph: icon::TERMINAL,
            danger: false,
        });
    }
    if aura.state.snapshot.capabilities.supports_sealskin_hub {
        items.push(DockSpec {
            id: "hub:open",
            label: "Hub".to_owned(),
            glyph: icon::LAYERS,
            danger: false,
        });
        items.push(DockSpec {
            id: "modal:pair",
            label: "Pair".to_owned(),
            glyph: icon::QR,
            danger: false,
        });
    }
    items.push(DockSpec {
        id: "disconnect",
        label: if narrow {
            "Leave".to_owned()
        } else {
            aura.translator.tl("hub.disconnect")
        },
        glyph: icon::POWER,
        danger: true,
    });
    items
}

/// Draws the Workspace Dock row, keeping every tile `>= 48` px wide on touch surfaces.
fn draw_workspace_dock_row(
    canvas: &mut Canvas,
    aura: &AuraCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
) {
    let mut items = build_workspace_dock_items(aura, rect[2] < 600.0);
    let gap = if rect[2] < 640.0 { TIGHT_GAP } else { GAP };
    if aura.metrics.touch {
        let max_tiles = (((rect[2] + gap) / (TOUCH_HIT_PX + gap)).floor() as usize).max(2);
        if items.len() > max_tiles {
            let leave = items.pop();
            items.truncate(max_tiles.saturating_sub(1));
            if let Some(last) = leave {
                items.push(last);
            }
        }
    }

    let count = items.len().max(1);
    let tile_w = (rect[2] - gap * ((count - 1) as f32)) / (count as f32);
    for (idx, item) in items.iter().enumerate() {
        let tx = rect[0] + (idx as f32) * (tile_w + gap);
        draw_dock_tile(
            canvas,
            aura,
            parent_bg,
            [tx, rect[1], tile_w, rect[3]],
            item,
        );
    }
}

/// Draws a touch-safe compact Workspace Dock row for portrait phones (`~350` px wide).
fn draw_compact_dock_row(
    canvas: &mut Canvas,
    aura: &AuraCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
) {
    let mut items = build_workspace_dock_items(aura, true);
    let max_tiles = (((rect[2] + TIGHT_GAP) / (TOUCH_HIT_PX + TIGHT_GAP)).floor() as usize).max(2);
    if items.len() > max_tiles {
        let leave = items.pop();
        items.truncate(max_tiles.saturating_sub(1));
        if let Some(last) = leave {
            items.push(last);
        }
    }

    let count = items.len().max(1);
    let tile_w = (rect[2] - TIGHT_GAP * ((count - 1) as f32)) / (count as f32);
    for (idx, item) in items.iter().enumerate() {
        let tx = rect[0] + (idx as f32) * (tile_w + TIGHT_GAP);
        draw_dock_tile(
            canvas,
            aura,
            parent_bg,
            [tx, rect[1], tile_w, rect[3]],
            item,
        );
    }
}

/// Draws one icon-over-label Workspace Dock button tile with smooth GPU hover bloom.
fn draw_dock_tile(
    canvas: &mut Canvas,
    aura: &AuraCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
    item: &DockSpec,
) {
    let focused = aura.focused_id == Some(item.id);
    let hover_t = aura.hover_t(canvas, item.id);
    let (base_top, base_bot, border_col) = if item.danger {
        let base = aura.theme.rose_danger.with_alpha(44);
        (
            base.blend_over(aura.theme.card_top),
            base.blend_over(aura.theme.card_bot),
            aura.theme.rose_danger.with_alpha(150),
        )
    } else {
        (aura.theme.card_top, aura.theme.card_bot, aura.theme.border)
    };
    let top_fill = ui_kit::lerp_color(
        base_top,
        aura.theme.chip_active_top.blend_over(base_top),
        hover_t * 0.5,
    );
    let bot_fill = ui_kit::lerp_color(
        base_bot,
        aura.theme.chip_active_bot.blend_over(base_bot),
        hover_t * 0.5,
    );
    let bg_solid = top_fill.lerp(bot_fill, 0.5).blend_over(parent_bg);
    let fg = if item.danger && aura.theme.rose_danger.contrast_ratio(bg_solid) >= 4.5 {
        aura.theme.rose_danger
    } else {
        best_ink(bg_solid, aura.palette)
    };

    if canvas.is_gpu() {
        if focused {
            canvas.focus_glow(rect, 12.0, 8.0, aura.palette.focus_halo.with_alpha(150));
        } else if hover_t > 0.02 {
            canvas.focus_glow(
                rect,
                12.0,
                6.0,
                PEARL_VIOLET.with_alpha(scale_u8(64, hover_t)),
            );
        }
    }
    let border = if focused {
        aura.palette.focus_halo
    } else {
        ui_kit::lerp_color(border_col, aura.theme.active_border, hover_t * 0.7)
    };
    ui_kit::glass_panel(
        canvas,
        rect,
        12.0,
        top_fill,
        bot_fill,
        border,
        aura.theme.specular_alpha / 2,
        Color::TRANSPARENT,
    );
    if focused {
        canvas.outline(rect, 12.0, 2.0, border);
    }

    let ico_h = (rect[3] * 0.44).clamp(16.0, 22.0);
    let ico_rect = [rect[0], rect[1] + 5.0, rect[2], ico_h];
    canvas.icon(ico_rect, 16.0, item.glyph, fg);

    let lbl_sz = 10.5;
    let lbl_y = rect[1] + rect[3] - 18.0;
    let lbl_w = (rect[2] - 8.0).max(10.0);
    let fit = canvas.fit_text_face(Face::Regular, lbl_sz, &item.label, lbl_w);
    let _ = canvas.text_clipped_face(
        [rect[0] + 4.0, lbl_y, lbl_w, 14.0],
        lbl_sz,
        Face::Regular,
        fg,
        TextAlign::Center,
        &fit,
    );

    canvas.tag_element(
        item.id,
        ElementRole::Button,
        &item.label,
        rect,
        focused,
        true,
        Some(fg),
        Some(bg_solid),
    );
}

/// Draws the Tier-2 Slide-Over Glass Drawer (`Video`, `Display`, `Audio/Pad`, `Stats`).
fn draw_tier2_drawer(canvas: &mut Canvas, aura: &AuraCtx<'_>, rect: [f32; 4], standalone: bool) {
    let touch = aura.metrics.touch;
    let glass_bg = aura.theme.capsule_bg_solid(aura.palette.bg_canvas);

    draw_capsule_shell(canvas, aura, rect, 20.0);

    let pad = if rect[3] < 420.0 { 10.0 } else { 14.0 };
    let inner_x = rect[0] + pad;
    let inner_w = (rect[2] - pad * 2.0).max(160.0);
    let bottom = rect[1] + rect[3] - pad;
    let mut y = rect[1] + pad;

    let hdr_h = if touch && standalone {
        TOUCH_HIT_PX
    } else if standalone {
        42.0
    } else {
        40.0
    };
    let tab_h = if touch { TOUCH_HIT_PX } else { 32.0 };
    let chrome_h = pad + hdr_h + 10.0 + tab_h + 10.0;
    canvas.begin_region(
        RegionKind::Chrome,
        "Selkies Drawer Header and Tabs",
        [rect[0], rect[1], rect[2], chrome_h.min(rect[3])],
    );

    draw_drawer_header(
        canvas,
        aura,
        glass_bg,
        [inner_x, y, inner_w, hdr_h],
        standalone,
    );
    y += hdr_h + 8.0;
    canvas.hairline_h(rect[0] + 1.0, y, rect[2] - 2.0, aura.theme.border);
    y += 8.0;

    draw_animated_drawer_tabs(canvas, aura, glass_bg, [inner_x, y, inner_w, tab_h]);
    y += tab_h + 8.0;
    canvas.hairline_h(rect[0] + 1.0, y, rect[2] - 2.0, aura.theme.border);
    y += 10.0;
    canvas.end_region();

    let content_h = (bottom - y).max(0.0);
    if content_h < 40.0 {
        return;
    }
    let content_rect = [inner_x, y, inner_w, content_h];
    canvas.begin_region(RegionKind::Content, "Selkies Drawer Content", content_rect);

    match aura.state.active_tab % 4 {
        0 => draw_drawer_video_tab(canvas, aura, glass_bg, content_rect),
        1 => draw_drawer_display_tab(canvas, aura, glass_bg, content_rect),
        2 => draw_drawer_audio_pad_tab(canvas, aura, glass_bg, content_rect),
        _ => draw_drawer_stats_tab(canvas, aura, glass_bg, content_rect),
    }

    canvas.end_region();
}

/// Draws the 4 Tier-2 drawer tabs (`Video`, `Display`, `Audio/Pad`, `Stats`) with a GPU-animated
/// sliding iridescent indicator driven by `state.motion.tab_spring`.
fn draw_animated_drawer_tabs(
    canvas: &mut Canvas,
    aura: &AuraCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
) {
    let active_tab = aura.state.active_tab % 4;
    let tab_pos = if canvas.is_gpu() {
        aura.state.motion.tab_spring.current.clamp(0.0, 3.0)
    } else {
        active_tab as f32
    };

    let tab_specs = [
        ("tab:0", "Video", "sections.video.title"),
        ("tab:1", "Display", "sections.screen.title"),
        ("tab:2", "Audio/Pad", "sections.audio.title"),
        ("tab:3", "Stats", "sections.stats.title"),
    ];

    let gap = TIGHT_GAP;
    let tab_w = (rect[2] - gap * 3.0) / 4.0;

    // Sliding glowing pill indicator behind the active tab on GPU.
    if canvas.is_gpu() {
        let ind_x = rect[0] + tab_pos * (tab_w + gap);
        let ind_rect = [ind_x, rect[1], tab_w, rect[3]];
        canvas.focus_glow(ind_rect, 10.0, 7.0, PEARL_VIOLET.with_alpha(86));
        canvas.grad_h(
            [
                ind_x + 6.0,
                rect[1] + rect[3] - 3.0,
                (tab_w - 12.0).max(8.0),
                3.0,
            ],
            1.5,
            PEARL_ROSE,
            PEARL_AQUA,
        );
    }

    let tabs: Vec<ChipSpec> = tab_specs
        .iter()
        .enumerate()
        .map(|(idx, (id, en, key))| ChipSpec {
            id,
            role: ElementRole::Tab,
            label: terse_tab_label(aura.translator, en, key),
            icon_glyph: None,
            active: idx == active_tab,
            danger: false,
            dot_color: None,
        })
        .collect();
    draw_chip_row(canvas, aura, parent_bg, rect, gap, &tabs);
}

/// Draws the Tier-2 Drawer header (`Manual Controls & Telemetry`).
fn draw_drawer_header(
    canvas: &mut Canvas,
    aura: &AuraCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
    standalone: bool,
) {
    let touch = aura.metrics.touch;
    let btn_h = if touch { TOUCH_HIT_PX } else { 32.0 };
    let btn_y = rect[1] + (rect[3] - btn_h) * 0.5;
    let fg = best_ink(parent_bg, aura.palette);
    let muted = best_muted_ink(parent_bg, &aura.theme, aura.palette);

    let right_w = if standalone {
        let back_w = if touch { 68.0 } else { 62.0 };
        let close_w = if touch { TOUCH_HIT_PX } else { 32.0 };
        let rec_w = if aura.r.recording {
            if touch { 62.0 } else { 56.0 }
        } else {
            0.0
        };
        let extra = if rec_w > 0.0 { rec_w + TIGHT_GAP } else { 0.0 };
        let total = extra + back_w + TIGHT_GAP + close_w;
        let mut bx = rect[0] + rect[2] - total;
        if rec_w > 0.0 {
            draw_glass_chip(
                canvas,
                aura,
                parent_bg,
                [bx, btn_y, rec_w, btn_h],
                &recording_chip(aura, muted),
            );
            bx += rec_w + TIGHT_GAP;
        }
        draw_glass_chip(
            canvas,
            aura,
            parent_bg,
            [bx, btn_y, back_w, btn_h],
            &ChipSpec {
                id: "drawer:toggle",
                role: ElementRole::Button,
                label: "Back".to_owned(),
                icon_glyph: Some(icon::ARROW_LEFT),
                active: false,
                danger: false,
                dot_color: None,
            },
        );
        bx += back_w + TIGHT_GAP;
        draw_icon_close_button(
            canvas,
            aura,
            parent_bg,
            [bx, btn_y, close_w, btn_h],
            "close_dashboard",
        );
        total + GAP
    } else {
        0.0
    };

    let title_w = (rect[2] - right_w).max(60.0);
    let title_str = if title_w >= 210.0 {
        "Manual Controls & Telemetry"
    } else {
        "Controls"
    };
    let fit_t = canvas.fit_text_face(Face::Bold, 14.0, title_str, title_w);
    let _ = canvas.text_clipped_face(
        [rect[0], rect[1] + 2.0, title_w, 18.0],
        14.0,
        Face::Bold,
        fg,
        TextAlign::Left,
        &fit_t,
    );

    let sub_y = rect[1] + 22.0;
    let sub_h = (rect[1] + rect[3] - sub_y).max(0.0);
    if sub_h >= 12.0 {
        let sub_text = session_subtitle(aura.state, title_w >= 200.0);
        let fit_s = canvas.fit_text_face(Face::Mono, 10.0, &sub_text, title_w);
        let _ = canvas.text_clipped_face(
            [rect[0], sub_y, title_w, sub_h],
            10.0,
            Face::Mono,
            muted,
            TextAlign::Left,
            &fit_s,
        );
    }

    canvas.tag_element(
        "selkies_drawer_title",
        ElementRole::Label,
        title_str,
        [rect[0], rect[1], title_w, rect[3]],
        false,
        false,
        Some(fg),
        Some(parent_bg),
    );
}

/// Draws Tab 0 (`Video`): Transport (when `enable_dual_mode`), real `dropdown:open:encoder` +
/// direct `set:encoder:*` chips from `state.allowed_encoders()`, Rate Control
/// (`set:rate_control_mode:cbr` / `crf`), draggable framerate/bitrate/CRF sliders, and animated
/// toggle rows.
fn draw_drawer_video_tab(
    canvas: &mut Canvas,
    aura: &AuraCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
) {
    let bottom = rect[1] + rect[3];
    let mut y = rect[1];
    let touch = aura.metrics.touch;
    let ctx = conditional_ctx(aura.state);
    let btn_h = if touch { TOUCH_HIT_PX } else { 30.0 };
    let slider_h = if touch { TOUCH_HIT_PX } else { 42.0 };
    let row_gap = 6.0;

    // 1. Transport selector ONLY when `r.enable_dual_mode`.
    if aura.r.enable_dual_mode && y + 14.0 + 4.0 + btn_h <= bottom {
        ui_kit::section_kicker(
            canvas,
            [rect[0], y, rect[2], 14.0],
            "TRANSPORT",
            None,
            aura.theme.accent_ink,
        );
        y += 18.0;
        let items = [
            ChipSpec {
                id: "set:transport:websockets",
                role: ElementRole::Chip,
                label: "WebSockets".to_owned(),
                icon_glyph: Some(icon::WIFI),
                active: aura.state.snapshot.transport == TransportKind::WebSockets,
                danger: false,
                dot_color: None,
            },
            ChipSpec {
                id: "set:transport:webrtc",
                role: ElementRole::Chip,
                label: "WebRTC".to_owned(),
                icon_glyph: Some(icon::ACTIVITY),
                active: aura.state.snapshot.transport == TransportKind::WebRtc,
                danger: false,
                dot_color: None,
            },
        ];
        draw_chip_row(
            canvas,
            aura,
            parent_bg,
            [rect[0], y, rect[2], btn_h],
            TIGHT_GAP,
            &items,
        );
        y += btn_h + row_gap + 2.0;
    }

    // 2. Encoder dropdown + direct `set:encoder:*` chips from `state.allowed_encoders()`.
    if aura.state.is_setting_visible("encoder") {
        let cur_enc = aura
            .state
            .settings
            .resolve("encoder", &ctx)
            .value
            .as_str()
            .unwrap_or("h264enc")
            .to_owned();
        let encoders = aura.state.allowed_encoders();

        if y + btn_h <= bottom {
            draw_dropdown_trigger_row(
                canvas,
                aura,
                parent_bg,
                [rect[0], y, rect[2], btn_h],
                "dropdown:open:encoder",
                "Video Encoder",
                &format_encoder_name(&cur_enc),
                "encoder",
            );
            y += btn_h + row_gap;
        }

        // Direct encoder chips (`set:encoder:<enc>`), cleanly wrapped so touch targets >= 48px.
        let per_row = if rect[2] >= 540.0 {
            encoders.len().clamp(1, 6)
        } else {
            3
        };
        let chip_h = if touch { TOUCH_HIT_PX } else { 26.0 };
        for chunk in encoders.chunks(per_row) {
            if y + chip_h > bottom {
                break;
            }
            let owned_ids: Vec<String> = chunk.iter().map(|e| format!("set:encoder:{e}")).collect();
            let chips: Vec<ChipSpec> = chunk
                .iter()
                .zip(owned_ids.iter())
                .map(|(enc, id)| ChipSpec {
                    id: id.as_str(),
                    role: ElementRole::Chip,
                    label: format_encoder_short(enc).to_owned(),
                    icon_glyph: None,
                    active: *enc == cur_enc,
                    danger: false,
                    dot_color: None,
                })
                .collect();
            draw_chip_row(
                canvas,
                aura,
                parent_bg,
                [rect[0], y, rect[2], chip_h],
                4.0,
                &chips,
            );
            y += chip_h + row_gap;
        }
    }

    // 3. Rate Control (`set:rate_control_mode:cbr` / `crf`) when enabled and visible.
    if aura.r.enable_rate_control
        && aura.state.is_setting_visible("rate_control_mode")
        && y + btn_h <= bottom
    {
        let cur_rc = aura
            .state
            .settings
            .resolve("rate_control_mode", &ctx)
            .value
            .as_str()
            .unwrap_or("cbr")
            .to_ascii_lowercase();
        let modes = aura.state.allowed_rate_controls();
        let owned_ids: Vec<String> = modes
            .iter()
            .map(|m| format!("set:rate_control_mode:{}", m.to_ascii_lowercase()))
            .collect();
        let chips: Vec<ChipSpec> = modes
            .iter()
            .zip(owned_ids.iter())
            .map(|(mode, id)| {
                let lower = mode.to_ascii_lowercase();
                let lbl = match lower.as_str() {
                    "cbr" => "CBR Bitrate",
                    "crf" => "CRF Quality",
                    "vbr" => "VBR Adaptive",
                    _ => mode.as_str(),
                };
                ChipSpec {
                    id: id.as_str(),
                    role: ElementRole::Chip,
                    label: lbl.to_owned(),
                    icon_glyph: None,
                    active: lower == cur_rc,
                    danger: false,
                    dot_color: None,
                }
            })
            .collect();
        draw_chip_row(
            canvas,
            aura,
            parent_bg,
            [rect[0], y, rect[2], btn_h],
            TIGHT_GAP,
            &chips,
        );
        y += btn_h + row_gap;
    }

    // 4. Draggable Video Sliders (`control:video.framerate`, `control:video.bitrate`,
    //    `control:video.crf`).
    let mut sliders: Vec<(&'static str, &'static str, &'static str, String)> = Vec::new();
    if aura.state.is_setting_visible("framerate") {
        let fps = setting_f32(aura.state, &ctx, "framerate", 60.0);
        sliders.push((
            "control:video.framerate",
            "framerate",
            "Frame Rate",
            format!("{fps:.0} fps"),
        ));
    }
    if aura.state.is_setting_visible("video_bitrate") {
        let kbps = setting_f32(aura.state, &ctx, "video_bitrate", 8000.0);
        let label = if kbps >= 1000.0 {
            format!("{:.1} Mbps", kbps / 1000.0)
        } else {
            format!("{kbps:.0} kbps")
        };
        sliders.push(("control:video.bitrate", "video_bitrate", "Bitrate", label));
    }
    if aura.state.is_setting_visible("video_crf") {
        let crf = setting_f32(aura.state, &ctx, "video_crf", 25.0);
        sliders.push((
            "control:video.crf",
            "video_crf",
            "Quality (CRF)",
            format!("CRF {crf:.0}"),
        ));
    }

    let cols: usize = if rect[2] >= 560.0 { 2 } else { 1 };
    let col_w = (rect[2] - GAP * ((cols - 1) as f32)) / (cols as f32);
    for row_chunk in sliders.chunks(cols) {
        if y + slider_h > bottom {
            break;
        }
        for (c_idx, (id, setting_key, title, val_txt)) in row_chunk.iter().enumerate() {
            let sx = rect[0] + (c_idx as f32) * (col_w + GAP);
            draw_draggable_slider_row(
                canvas,
                aura,
                parent_bg,
                [sx, y, col_w, slider_h],
                id,
                setting_key,
                title,
                val_txt,
            );
        }
        y += slider_h + row_gap;
    }

    // 5. Conditional animated toggle switches for video features.
    let toggles: Vec<&'static ControlSpec> = filter_controls(
        Some(ControlCategory::Video),
        "",
        aura.state.snapshot.transport,
        aura.state.snapshot.capabilities,
        false,
    )
    .into_iter()
    .filter(|spec| {
        matches!(spec.widget, ControlWidgetKind::Toggle)
            && spec.id != "video.stream_toggle"
            && spec
                .setting_key
                .is_none_or(|k| aura.state.is_setting_visible(k))
    })
    .collect();

    let toggle_h = if touch { TOUCH_HIT_PX } else { 36.0 };
    for row_chunk in toggles.chunks(cols) {
        if y + toggle_h > bottom {
            break;
        }
        for (c_idx, spec) in row_chunk.iter().enumerate() {
            let rx = rect[0] + (c_idx as f32) * (col_w + GAP);
            draw_animated_control_toggle_row(
                canvas,
                aura,
                &ctx,
                parent_bg,
                [rx, y, col_w, toggle_h],
                spec,
            );
        }
        y += toggle_h + row_gap;
    }
}

/// Draws Tab 1 (`Display`): Add Secondary Display (`display2:open_picker`), real dropdown triggers
/// (`dropdown:open:scaling_dpi`, `dropdown:open:resolution`), and visible Display & Pointer toggle
/// switches strictly gated on `is_setting_visible`.
fn draw_drawer_display_tab(
    canvas: &mut Canvas,
    aura: &AuraCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
) {
    let bottom = rect[1] + rect[3];
    let mut y = rect[1];
    let touch = aura.metrics.touch;
    let ctx = conditional_ctx(aura.state);
    let btn_h = if touch { TOUCH_HIT_PX } else { 32.0 };
    let toggle_h = if touch { TOUCH_HIT_PX } else { 38.0 };
    let row_gap = 6.0;
    let cols: usize = if rect[2] >= 560.0 { 2 } else { 1 };
    let col_w = (rect[2] - GAP * ((cols - 1) as f32)) / (cols as f32);

    // 1. Add Secondary Display button when supported on primary display.
    if !aura.r.is_secondary_display && aura.r.second_screen && y + btn_h <= bottom {
        draw_glass_chip(
            canvas,
            aura,
            parent_bg,
            [rect[0], y, rect[2], btn_h],
            &ChipSpec {
                id: "display2:open_picker",
                role: ElementRole::Button,
                label: "Add Secondary Display".to_owned(),
                icon_glyph: Some(icon::MONITOR),
                active: aura.state.screen_placement.open,
                danger: false,
                dot_color: None,
            },
        );
        y += btn_h + row_gap;
    }

    // 2. Scaling DPI and Resolution dropdown triggers.
    let mut pickers: Vec<(&'static str, &'static str, String, &'static str)> = Vec::new();
    if aura.state.is_setting_visible("scaling_dpi") {
        let dpi = setting_f32(aura.state, &ctx, "scaling_dpi", 96.0);
        let pct = ((dpi / 96.0) * 100.0).round();
        pickers.push((
            "dropdown:open:scaling_dpi",
            "Desktop Scaling",
            format!("{pct:.0}% ({dpi:.0} DPI)"),
            "scaling_dpi",
        ));
    }
    if aura.state.is_setting_visible("manual_resolution") {
        let manual = setting_bool(aura.state, &ctx, "manual_resolution", false);
        let res_val = if manual {
            let mw = setting_f32(aura.state, &ctx, "manual_width", 1920.0);
            let mh = setting_f32(aura.state, &ctx, "manual_height", 1080.0);
            format!("{mw:.0}x{mh:.0}")
        } else {
            "Match Window".to_owned()
        };
        pickers.push((
            "dropdown:open:resolution",
            "Resolution",
            res_val,
            "resolution",
        ));
    }

    for row_chunk in pickers.chunks(cols) {
        if y + btn_h > bottom {
            break;
        }
        for (c_idx, (id, title, val, key)) in row_chunk.iter().enumerate() {
            let px = rect[0] + (c_idx as f32) * (col_w + GAP);
            draw_dropdown_trigger_row(
                canvas,
                aura,
                parent_bg,
                [px, y, col_w, btn_h],
                id,
                title,
                val,
                key,
            );
        }
        y += btn_h + row_gap;
    }

    // 3. Display & Pointer toggles strictly gated on `is_setting_visible`.
    let mut toggles: Vec<&'static ControlSpec> = filter_controls(
        Some(ControlCategory::Display),
        "",
        aura.state.snapshot.transport,
        aura.state.snapshot.capabilities,
        false,
    )
    .into_iter()
    .filter(|spec| {
        matches!(spec.widget, ControlWidgetKind::Toggle)
            && !matches!(spec.id, "display.seamless_mode")
            && spec
                .setting_key
                .is_none_or(|k| aura.state.is_setting_visible(k))
    })
    .collect();

    let pointer_toggles = filter_controls(
        Some(ControlCategory::Input),
        "",
        aura.state.snapshot.transport,
        aura.state.snapshot.capabilities,
        false,
    )
    .into_iter()
    .filter(|spec| {
        matches!(
            spec.id,
            "input.browser_cursors"
                | "input.raw_pointer_motion"
                | "input.keyboard_keys_only"
                | "input.mac_cmd_as_ctrl"
        ) && spec
            .setting_key
            .is_none_or(|k| aura.state.is_setting_visible(k))
    });
    toggles.extend(pointer_toggles);

    for row_chunk in toggles.chunks(cols) {
        if y + toggle_h > bottom {
            break;
        }
        for (c_idx, spec) in row_chunk.iter().enumerate() {
            let rx = rect[0] + (c_idx as f32) * (col_w + GAP);
            draw_animated_control_toggle_row(
                canvas,
                aura,
                &ctx,
                parent_bg,
                [rx, y, col_w, toggle_h],
                spec,
            );
        }
        y += toggle_h + row_gap;
    }
}

/// Draws Tab 2 (`Audio/Pad`): draggable `control:audio.bitrate` slider, `dropdown:open:audio_input`
/// / `dropdown:open:audio_output`, `gamepad:touch_toggle`, `gamepad:rumble_toggle`, real
/// [`ui_kit::live_gamepad_visualizer`] for `state.live_gamepads`, and Viewer Grants.
fn draw_drawer_audio_pad_tab(
    canvas: &mut Canvas,
    aura: &AuraCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
) {
    let bottom = rect[1] + rect[3];
    let mut y = rect[1];
    let touch = aura.metrics.touch;
    let ctx = conditional_ctx(aura.state);
    let btn_h = if touch { TOUCH_HIT_PX } else { 32.0 };
    let slider_h = if touch { TOUCH_HIT_PX } else { 42.0 };
    let toggle_h = if touch { TOUCH_HIT_PX } else { 36.0 };
    let row_gap = 6.0;
    let cols: usize = if rect[2] >= 560.0 { 2 } else { 1 };
    let col_w = (rect[2] - GAP * ((cols - 1) as f32)) / (cols as f32);

    // 1. Audio Bitrate draggable slider.
    if aura.r.audio_settings
        && aura.state.is_setting_visible("audio_bitrate")
        && y + slider_h <= bottom
    {
        let raw_bps = setting_f32(aura.state, &ctx, "audio_bitrate", 128_000.0);
        let kbps = if raw_bps >= 1000.0 {
            raw_bps / 1000.0
        } else {
            raw_bps
        };
        draw_draggable_slider_row(
            canvas,
            aura,
            parent_bg,
            [rect[0], y, rect[2], slider_h],
            "control:audio.bitrate",
            "audio_bitrate",
            "Audio Bitrate",
            &format!("{kbps:.0} kbps"),
        );
        y += slider_h + row_gap;
    }

    // 2. Audio Input & Output device dropdown triggers.
    if aura.r.audio_settings && y + btn_h <= bottom {
        let in_lbl = short_audio_device_label(
            &aura.state.audio_devices.inputs,
            &aura.state.audio_devices.selected_input,
            "System Default",
        );
        let out_lbl = short_audio_device_label(
            &aura.state.audio_devices.outputs,
            &aura.state.audio_devices.selected_output,
            "System Default",
        );
        if cols == 2 {
            draw_dropdown_trigger_row(
                canvas,
                aura,
                parent_bg,
                [rect[0], y, col_w, btn_h],
                "dropdown:open:audio_input",
                "Audio Input",
                &in_lbl,
                "audio_input",
            );
            draw_dropdown_trigger_row(
                canvas,
                aura,
                parent_bg,
                [rect[0] + col_w + GAP, y, col_w, btn_h],
                "dropdown:open:audio_output",
                "Audio Output",
                &out_lbl,
                "audio_output",
            );
            y += btn_h + row_gap;
        } else {
            draw_dropdown_trigger_row(
                canvas,
                aura,
                parent_bg,
                [rect[0], y, rect[2], btn_h],
                "dropdown:open:audio_input",
                "Audio Input",
                &in_lbl,
                "audio_input",
            );
            y += btn_h + row_gap;
            if y + btn_h <= bottom {
                draw_dropdown_trigger_row(
                    canvas,
                    aura,
                    parent_bg,
                    [rect[0], y, rect[2], btn_h],
                    "dropdown:open:audio_output",
                    "Audio Output",
                    &out_lbl,
                    "audio_output",
                );
                y += btn_h + row_gap;
            }
        }
    }

    // 3. Gamepad Controls (`gamepad:touch_toggle` & `gamepad:rumble_toggle`).
    if aura.r.gamepads && !aura.r.is_secondary_display {
        let pad_rows = [
            (
                "gamepad:touch_toggle",
                "touch_gamepad",
                "On-Screen Touch Gamepad",
                aura.state.touch_gamepad_open,
            ),
            (
                "gamepad:rumble_toggle",
                "gamepad_rumble",
                "Controller Rumble",
                aura.state.gamepad_rumble,
            ),
        ];
        for row_chunk in pad_rows.chunks(cols) {
            if y + toggle_h > bottom {
                break;
            }
            for (c_idx, (id, key, label, on)) in row_chunk.iter().enumerate() {
                let rx = rect[0] + (c_idx as f32) * (col_w + GAP);
                draw_animated_simple_toggle_row(
                    canvas,
                    aura,
                    parent_bg,
                    [rx, y, col_w, toggle_h],
                    id,
                    key,
                    label,
                    *on,
                );
            }
            y += toggle_h + row_gap;
        }

        // 4. Live Gamepad Visualizer (real `ui_kit::live_gamepad_visualizer` or clean hint).
        let vis_card_h = if aura.state.live_gamepads.is_empty() {
            54.0
        } else {
            136.0_f32.min((bottom - y).max(0.0))
        };
        if vis_card_h >= 50.0 && y + vis_card_h <= bottom {
            let vis_card = [rect[0], y, rect[2], vis_card_h];
            let card_bg = aura.theme.card_bg_solid(parent_bg);
            let fg = best_ink(card_bg, aura.palette);
            let muted = best_muted_ink(card_bg, &aura.theme, aura.palette);
            ui_kit::glass_panel(
                canvas,
                vis_card,
                12.0,
                aura.theme.card_top,
                aura.theme.card_bot,
                aura.theme.border,
                aura.theme.specular_alpha / 3,
                Color::TRANSPARENT,
            );

            if let Some(pad) = aura.state.live_gamepads.first() {
                let name = if pad.name.trim().is_empty() {
                    format!("Controller {}", pad.index + 1)
                } else {
                    pad.name.clone()
                };
                let count_tag = format!("{} ACTIVE", aura.state.live_gamepads.len());
                ui_kit::section_kicker(
                    canvas,
                    [
                        vis_card[0] + 10.0,
                        vis_card[1] + 6.0,
                        vis_card[2] - 20.0,
                        15.0,
                    ],
                    &name,
                    Some((&count_tag, aura.theme.emerald)),
                    fg,
                );
                let pad_rect = [
                    vis_card[0] + 10.0,
                    vis_card[1] + 24.0,
                    (vis_card[2] - 20.0).max(48.0),
                    (vis_card_h - 30.0).max(28.0),
                ];
                ui_kit::live_gamepad_visualizer(canvas, pad_rect, pad, aura.palette);
                canvas.tag_element(
                    "selkies_live_gamepad",
                    ElementRole::Chart,
                    &name,
                    vis_card,
                    false,
                    false,
                    Some(fg),
                    Some(card_bg),
                );
            } else {
                let ico_rect = [
                    vis_card[0] + 12.0,
                    vis_card[1] + (vis_card_h - 24.0) * 0.5,
                    24.0,
                    24.0,
                ];
                canvas.icon(ico_rect, 18.0, icon::GAMEPAD, muted);
                let hint_x = ico_rect[0] + 32.0;
                let hint_w = (vis_card[0] + vis_card[2] - hint_x - 10.0).max(40.0);
                let fit_h1 =
                    canvas.fit_text_face(Face::Bold, 11.5, "No controller active yet", hint_w);
                let fit_h2 = canvas.fit_text_face(
                    Face::Regular,
                    10.5,
                    "Press any button on a gamepad to inspect live inputs.",
                    hint_w,
                );
                let _ = canvas.text_clipped_face(
                    [hint_x, vis_card[1] + 10.0, hint_w, 15.0],
                    11.5,
                    Face::Bold,
                    fg,
                    TextAlign::Left,
                    &fit_h1,
                );
                let _ = canvas.text_clipped_face(
                    [hint_x, vis_card[1] + 28.0, hint_w, 15.0],
                    10.5,
                    Face::Regular,
                    muted,
                    TextAlign::Left,
                    &fit_h2,
                );
            }
            y += vis_card_h + row_gap;
        }
    }

    // 5. Viewer Grants roster when connected viewers are present.
    let grant_h = if touch { TOUCH_HIT_PX } else { 36.0 };
    if !aura.state.viewer_grants.is_empty() && y + 18.0 + grant_h <= bottom {
        ui_kit::section_kicker(
            canvas,
            [rect[0], y, rect[2], 14.0],
            "VIEWER GRANTS",
            None,
            aura.theme.accent_ink,
        );
        y += 18.0;

        for entry in &aura.state.viewer_grants {
            if y + grant_h > bottom {
                break;
            }
            let btn_w = if touch { 68.0 } else { 64.0 };
            let label_w = (rect[2] - btn_w * 2.0 - TIGHT_GAP * 2.0).max(60.0);
            let row_rect = [rect[0], y, label_w, grant_h];
            let row_bg = aura.theme.card_bg_solid(parent_bg);
            let fg = best_ink(row_bg, aura.palette);
            ui_kit::glass_panel(
                canvas,
                row_rect,
                10.0,
                aura.theme.card_top,
                aura.theme.card_bot,
                aura.theme.border,
                aura.theme.specular_alpha / 3,
                Color::TRANSPARENT,
            );
            let fit_name = canvas.fit_text_face(Face::Regular, 11.5, &entry.label, label_w - 16.0);
            let _ = canvas.text_clipped_face(
                [
                    row_rect[0] + 8.0,
                    row_rect[1] + (grant_h - 15.0) * 0.5,
                    label_w - 16.0,
                    15.0,
                ],
                11.5,
                Face::Regular,
                fg,
                TextAlign::Left,
                &fit_name,
            );
            canvas.tag_element(
                &format!("viewer:{}", entry.client_id),
                ElementRole::ListItem,
                &entry.label,
                row_rect,
                false,
                false,
                Some(fg),
                Some(row_bg),
            );

            let input_id = format!("grant_input:{}", entry.client_id);
            let input_x = rect[0] + label_w + TIGHT_GAP;
            draw_glass_chip(
                canvas,
                aura,
                parent_bg,
                [input_x, y, btn_w, grant_h],
                &ChipSpec {
                    id: &input_id,
                    role: ElementRole::Toggle,
                    label: if entry.has_input {
                        "In:ON".to_owned()
                    } else {
                        "In:OFF".to_owned()
                    },
                    icon_glyph: None,
                    active: entry.has_input,
                    danger: false,
                    dot_color: Some(if entry.has_input {
                        aura.theme.emerald
                    } else {
                        aura.theme.text_muted
                    }),
                },
            );

            let pad_id = format!("grant_pad:{}", entry.client_id);
            let pad_x = input_x + btn_w + TIGHT_GAP;
            draw_glass_chip(
                canvas,
                aura,
                parent_bg,
                [pad_x, y, btn_w, grant_h],
                &ChipSpec {
                    id: &pad_id,
                    role: ElementRole::Toggle,
                    label: if entry.has_pad {
                        "Pad:ON".to_owned()
                    } else {
                        "Pad:OFF".to_owned()
                    },
                    icon_glyph: None,
                    active: entry.has_pad,
                    danger: false,
                    dot_color: Some(if entry.has_pad {
                        aura.theme.emerald
                    } else {
                        aura.theme.text_muted
                    }),
                },
            );
            y += grant_h + row_gap;
        }
    }
}

/// Draws Tab 3 (`Stats`): Floating Stats Overlay selector (`set:stats_overlay:0..2`), live
/// [`Canvas::area_sparkline`], [`ui_kit::stacked_waterfall_bar`], real `stream_info` pipeline
/// audit, and 12 WebSockets / 16 WebRTC telemetry tiles.
fn draw_drawer_stats_tab(
    canvas: &mut Canvas,
    aura: &AuraCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
) {
    let bottom = rect[1] + rect[3];
    let mut y = rect[1];
    let touch = aura.metrics.touch;
    let gap = 8.0;

    // 1. Direct Floating Stats Overlay selector (`set:stats_overlay:0..2`).
    let hud_h = if touch { TOUCH_HIT_PX } else { 28.0 };
    if y + hud_h <= bottom {
        draw_stats_overlay_stops_row(canvas, aura, parent_bg, [rect[0], y, rect[2], hud_h], 6.0);
        y += hud_h + gap;
    }

    // 2. Live FPS Area Sparkline Card.
    let chart_h = if rect[3] < 260.0 { 60.0 } else { 82.0 };
    if y + chart_h <= bottom {
        let chart_rect = [rect[0], y, rect[2], chart_h];
        let card_bg = aura.theme.card_bg_solid(parent_bg);
        let fg = best_ink(card_bg, aura.palette);
        ui_kit::glass_panel(
            canvas,
            chart_rect,
            12.0,
            aura.theme.card_top,
            aura.theme.card_bot,
            aura.theme.border,
            aura.theme.specular_alpha / 2,
            Color::TRANSPARENT,
        );

        let latest = aura.state.telemetry.latest();
        let fps = latest.map_or(aura.state.snapshot.telemetry.fps, |s| s.fps);
        let rtt = latest.map_or(aura.state.snapshot.telemetry.rtt_ms, |s| s.rtt_ms);
        let proto = match aura.state.snapshot.transport {
            TransportKind::WebSockets => "WebSockets",
            TransportKind::WebRtc => "WebRTC",
        };
        let hdr = format!("{fps:.0} FPS · {rtt:.1} ms · {proto}");
        let fit_hdr = canvas.fit_text_face(Face::MonoBold, 11.0, &hdr, chart_rect[2] - 20.0);
        let _ = canvas.text_clipped_face(
            [
                chart_rect[0] + 10.0,
                chart_rect[1] + 5.0,
                chart_rect[2] - 20.0,
                15.0,
            ],
            11.0,
            Face::MonoBold,
            fg,
            TextAlign::Left,
            &fit_hdr,
        );

        let series = aura.state.telemetry.fps_series();
        let spark_rect = [
            chart_rect[0] + 10.0,
            chart_rect[1] + 22.0,
            (chart_rect[2] - 20.0).max(16.0),
            (chart_h - 28.0).max(14.0),
        ];
        let stroke = if aura.theme.dark {
            PEARL_ROSE
        } else {
            aura.theme.accent_ink
        };
        let fill_top = stroke.with_alpha(96);
        if !series.is_empty() {
            let max_fps = series.iter().copied().fold(60.0_f32, f32::max).max(30.0);
            canvas.area_sparkline(spark_rect, &series, max_fps, stroke, fill_top);
        } else {
            let fallback = [aura.state.snapshot.telemetry.fps.max(1.0)];
            canvas.area_sparkline(spark_rect, &fallback, 60.0, stroke, fill_top);
        }

        canvas.tag_element(
            "selkies_stats_sparkline",
            ElementRole::Chart,
            &hdr,
            chart_rect,
            false,
            false,
            Some(fg),
            Some(card_bg),
        );
        y += chart_h + gap;
    }

    // 3. End-to-End 5-Stage Latency Waterfall Bar.
    let wf_card_h = 44.0;
    if y + wf_card_h <= bottom {
        let wf_rect = [rect[0], y, rect[2], wf_card_h];
        let card_bg = aura.theme.card_bg_solid(parent_bg);
        let fg = best_ink(card_bg, aura.palette);
        ui_kit::glass_panel(
            canvas,
            wf_rect,
            12.0,
            aura.theme.card_top,
            aura.theme.card_bot,
            aura.theme.border,
            aura.theme.specular_alpha / 3,
            Color::TRANSPARENT,
        );
        let stages = aura.state.telemetry.pipeline_waterfall();
        let total_ms: f32 = stages.iter().map(|s| s.duration_ms).sum();
        let total_tag = format!("{total_ms:.1} ms");
        ui_kit::section_kicker(
            canvas,
            [wf_rect[0] + 10.0, wf_rect[1] + 4.0, wf_rect[2] - 20.0, 14.0],
            "LATENCY WATERFALL",
            Some((&total_tag, aura.theme.emerald)),
            aura.theme.kicker,
        );
        let segs = [
            (stages[0].duration_ms, PEARL_AQUA),
            (stages[1].duration_ms, PEARL_VIOLET),
            (stages[2].duration_ms, PEARL_ROSE),
            (stages[3].duration_ms, aura.theme.emerald),
            (stages[4].duration_ms, aura.theme.amber),
        ];
        ui_kit::stacked_waterfall_bar(
            canvas,
            [
                wf_rect[0] + 10.0,
                wf_rect[1] + 22.0,
                (wf_rect[2] - 20.0).max(20.0),
                12.0,
            ],
            &segs,
            6.0,
        );
        canvas.tag_element(
            "selkies_stats_waterfall",
            ElementRole::Chart,
            &format!("Pipeline {total_tag}"),
            wf_rect,
            false,
            false,
            Some(fg),
            Some(card_bg),
        );
        y += wf_card_h + gap;
    }

    // 4. Real `stream_info` Pipeline Audit card.
    let audit_h = 46.0;
    if y + audit_h <= bottom {
        let audit_rect = [rect[0], y, rect[2], audit_h];
        let card_bg = aura.theme.card_bg_solid(parent_bg);
        let fg = best_ink(card_bg, aura.palette);
        let muted = best_muted_ink(card_bg, &aura.theme, aura.palette);
        ui_kit::glass_panel(
            canvas,
            audit_rect,
            12.0,
            aura.theme.card_top,
            aura.theme.card_bot,
            aura.theme.border,
            aura.theme.specular_alpha / 3,
            Color::TRANSPARENT,
        );

        let info = &aura.state.stream_info;
        let cap = if info.capture.is_empty() {
            "capture"
        } else {
            info.capture.as_str()
        };
        let enc = if info.encoder_name.is_empty() {
            "encoder"
        } else {
            info.encoder_name.as_str()
        };
        let dec = if info.decoder_name.is_empty() {
            "decoder"
        } else {
            info.decoder_name.as_str()
        };
        let zc_tag = if info.zero_copy {
            "ZERO-COPY"
        } else if info.hardware_encode {
            "HW ENCODE"
        } else {
            "PIPELINE"
        };
        ui_kit::section_kicker(
            canvas,
            [
                audit_rect[0] + 10.0,
                audit_rect[1] + 4.0,
                audit_rect[2] - 20.0,
                14.0,
            ],
            "PIPELINE AUDIT",
            Some((
                zc_tag,
                if info.zero_copy || info.hardware_encode {
                    aura.theme.emerald
                } else {
                    muted
                },
            )),
            aura.theme.kicker,
        );
        let line = format!("{cap} -> {enc} -> {dec}");
        let fit_line = canvas.fit_text_face(Face::Mono, 10.5, &line, audit_rect[2] - 20.0);
        let _ = canvas.text_clipped_face(
            [
                audit_rect[0] + 10.0,
                audit_rect[1] + 22.0,
                audit_rect[2] - 20.0,
                16.0,
            ],
            10.5,
            Face::Mono,
            fg,
            TextAlign::Left,
            &fit_line,
        );
        y += audit_h + gap;
    }

    // 5. Dynamic 12 WebSockets or 16 WebRTC Telemetry Tiles Grid.
    let tiles = aura
        .state
        .telemetry
        .tiles_for_transport(aura.state.snapshot.transport);
    let cols: usize = if rect[2] >= 540.0 {
        4
    } else if rect[2] >= 310.0 {
        3
    } else {
        2
    };
    let tile_h = if rect[3] < 260.0 { 36.0 } else { 42.0 };
    let tile_w = (rect[2] - TIGHT_GAP * ((cols - 1) as f32)) / (cols as f32);

    for (idx, tile) in tiles.iter().enumerate() {
        let col = idx % cols;
        let row = idx / cols;
        let ty = y + (row as f32) * (tile_h + TIGHT_GAP);
        if ty + tile_h > bottom {
            break;
        }
        let tx = rect[0] + (col as f32) * (tile_w + TIGHT_GAP);
        let tile_rect = [tx, ty, tile_w, tile_h];
        let tile_bg = aura.theme.card_bg_solid(parent_bg);
        let fg = best_ink(tile_bg, aura.palette);
        let muted = best_muted_ink(tile_bg, &aura.theme, aura.palette);
        ui_kit::glass_panel(
            canvas,
            tile_rect,
            10.0,
            aura.theme.card_top,
            aura.theme.card_bot,
            if tile.warn {
                aura.theme.amber
            } else {
                aura.theme.border
            },
            aura.theme.specular_alpha / 3,
            Color::TRANSPARENT,
        );

        let lbl = aura.translator.tl(tile.label_key);
        let val = if tile.unit.is_empty() {
            tile.value.clone()
        } else {
            format!("{} {}", tile.value, tile.unit)
        };
        let iw = (tile_w - 14.0).max(12.0);
        let fit_lbl = canvas.fit_text_face(Face::Regular, 9.5, &lbl, iw);
        let fit_val = canvas.fit_text_face(Face::MonoBold, 11.5, &val, iw);
        let _ = canvas.text_clipped_face(
            [tx + 7.0, ty + 4.0, iw, 13.0],
            9.5,
            Face::Regular,
            muted,
            TextAlign::Left,
            &fit_lbl,
        );
        let _ = canvas.text_clipped_face(
            [tx + 7.0, ty + tile_h - 19.0, iw, 15.0],
            11.5,
            Face::MonoBold,
            if tile.warn { aura.theme.amber } else { fg },
            TextAlign::Left,
            &fit_val,
        );
        canvas.tag_element(
            &format!("stat:{}", tile.key),
            ElementRole::Label,
            &format!("{lbl}: {val}"),
            tile_rect,
            false,
            false,
            Some(fg),
            Some(tile_bg),
        );
    }
}

/// Draws a full-width dropdown trigger row (`dropdown:open:<key>`) with label, current value pill,
/// and chevron icon.
#[expect(
    clippy::too_many_arguments,
    reason = "internal helper pairs dropdown trigger geometry, semantic id, labels, and active key"
)]
fn draw_dropdown_trigger_row(
    canvas: &mut Canvas,
    aura: &AuraCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
    id: &str,
    label: &str,
    value: &str,
    setting_key: &str,
) {
    let focused = aura.focused_id == Some(id);
    let hover_t = aura.hover_t(canvas, id);
    let open = aura
        .state
        .open_dropdown
        .as_ref()
        .is_some_and(|d| d.setting_key == setting_key);
    let (base_top, base_bot) = if open {
        (
            aura.theme.chip_active_top.blend_over(aura.theme.card_top),
            aura.theme.chip_active_bot.blend_over(aura.theme.card_bot),
        )
    } else {
        (aura.theme.card_top, aura.theme.card_bot)
    };
    let top_fill = ui_kit::lerp_color(
        base_top,
        aura.theme.chip_active_top.blend_over(base_top),
        hover_t * 0.5,
    );
    let bot_fill = ui_kit::lerp_color(
        base_bot,
        aura.theme.chip_active_bot.blend_over(base_bot),
        hover_t * 0.5,
    );
    let bg_solid = top_fill.lerp(bot_fill, 0.5).blend_over(parent_bg);
    let fg = best_ink(bg_solid, aura.palette);
    let muted = best_muted_ink(bg_solid, &aura.theme, aura.palette);

    if canvas.is_gpu() && focused {
        canvas.focus_glow(rect, 10.0, 7.0, aura.palette.focus_halo.with_alpha(150));
    }
    let border = if focused {
        aura.palette.focus_halo
    } else if open {
        aura.theme.active_border
    } else {
        ui_kit::lerp_color(aura.theme.border, aura.theme.active_border, hover_t * 0.7)
    };
    ui_kit::glass_panel(
        canvas,
        rect,
        10.0,
        top_fill,
        bot_fill,
        border,
        aura.theme.specular_alpha / 3,
        Color::TRANSPARENT,
    );
    if focused {
        canvas.outline(rect, 10.0, 2.0, border);
    }

    let pad_x = 10.0;
    let chev_w = 16.0;
    let val_w = (rect[2] * 0.44).clamp(64.0, 150.0);
    let lbl_w = (rect[2] - pad_x * 2.0 - val_w - chev_w - 8.0).max(32.0);
    let fit_lbl = canvas.fit_text_face(Face::Regular, 11.5, label, lbl_w);
    let _ = canvas.text_clipped_face(
        [rect[0] + pad_x, rect[1], lbl_w, rect[3]],
        11.5,
        Face::Regular,
        fg,
        TextAlign::Left,
        &fit_lbl,
    );
    let val_x = rect[0] + rect[2] - pad_x - chev_w - val_w - 4.0;
    let fit_val = canvas.fit_text_face(Face::MonoBold, 11.0, value, val_w);
    let val_col = if aura.theme.accent_ink.contrast_ratio(bg_solid) >= 4.5 {
        aura.theme.accent_ink
    } else {
        muted
    };
    let _ = canvas.text_clipped_face(
        [val_x, rect[1], val_w, rect[3]],
        11.0,
        Face::MonoBold,
        val_col,
        TextAlign::Right,
        &fit_val,
    );
    canvas.icon(
        [rect[0] + rect[2] - pad_x - chev_w, rect[1], chev_w, rect[3]],
        13.0,
        icon::CHEVRON_DOWN,
        muted,
    );

    canvas.tag_element(
        id,
        ElementRole::Button,
        label,
        rect,
        focused,
        true,
        Some(fg),
        Some(bg_solid),
    );
}

/// Draws a draggable slider row backed by [`widgets::slider_fraction_for_setting`] and tagged with
/// [`ElementRole::Slider`].
#[expect(
    clippy::too_many_arguments,
    reason = "internal helper renders labeled draggable slider row with semantic id, setting key, and value readout"
)]
fn draw_draggable_slider_row(
    canvas: &mut Canvas,
    aura: &AuraCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
    id: &str,
    setting_key: &str,
    label: &str,
    val_text: &str,
) {
    let focused = aura.focused_id == Some(id);
    let hover_t = aura.hover_t(canvas, id);
    let frac = widgets::slider_fraction_for_setting(setting_key, aura.state);
    let locked = aura
        .state
        .settings
        .server_setting(setting_key)
        .is_some_and(|s| s.locked);

    let bg_solid = aura.theme.card_bg_solid(parent_bg);
    let fg = best_ink(bg_solid, aura.palette);

    if canvas.is_gpu() && focused {
        canvas.focus_glow(rect, 11.0, 7.0, aura.palette.focus_halo.with_alpha(150));
    }
    let border = if focused {
        aura.palette.focus_halo
    } else {
        ui_kit::lerp_color(aura.theme.border, aura.theme.active_border, hover_t * 0.7)
    };
    ui_kit::glass_panel(
        canvas,
        rect,
        11.0,
        aura.theme.card_top,
        aura.theme.card_bot,
        border,
        aura.theme.specular_alpha / 3,
        Color::TRANSPARENT,
    );
    if focused {
        canvas.outline(rect, 11.0, 2.0, border);
    }

    let pad_x = 10.0;
    let top_y = rect[1] + 4.0;
    let val_w = 80.0;
    let val_x = rect[0] + rect[2] - pad_x - val_w;
    let lbl_w = (val_x - (rect[0] + pad_x) - 6.0).max(24.0);
    let fit_lbl = canvas.fit_text_face(Face::Regular, 11.5, label, lbl_w);
    let _ = canvas.text_clipped_face(
        [rect[0] + pad_x, top_y, lbl_w, 15.0],
        11.5,
        Face::Regular,
        fg,
        TextAlign::Left,
        &fit_lbl,
    );
    let val_col = if aura.theme.accent_ink.contrast_ratio(bg_solid) >= 4.5 {
        aura.theme.accent_ink
    } else {
        fg
    };
    let fit_val = canvas.fit_text_face(Face::MonoBold, 11.0, val_text, val_w);
    let _ = canvas.text_clipped_face(
        [val_x, top_y, val_w, 15.0],
        11.0,
        Face::MonoBold,
        val_col,
        TextAlign::Right,
        &fit_val,
    );

    let bar_y = rect[1] + rect[3] - 18.0;
    ui_kit::slider_bar(
        canvas,
        [
            rect[0] + pad_x,
            bar_y,
            (rect[2] - pad_x * 2.0).max(24.0),
            15.0,
        ],
        frac,
        PEARL_ROSE,
        PEARL_VIOLET,
        aura.theme.recessed,
        Color::WHITE,
        focused,
    );

    canvas.tag_element(
        id,
        ElementRole::Slider,
        label,
        rect,
        focused,
        !locked,
        Some(fg),
        Some(bg_solid),
    );
}

/// Draws a single `CONTROL_CATALOG` toggle row using [`ui_kit::toggle_switch_animated`] and a
/// setting precedence pill.
fn draw_animated_control_toggle_row(
    canvas: &mut Canvas,
    aura: &AuraCtx<'_>,
    ctx: &ConditionalContext,
    parent_bg: Color,
    rect: [f32; 4],
    spec: &'static ControlSpec,
) {
    let id = format!("control:{}", spec.id);
    let key = spec.setting_key.unwrap_or(spec.id);
    let resolved = aura.state.settings.resolve(key, ctx);
    let active = resolved.value.as_bool().unwrap_or(false);
    let locked = resolved.precedence == SettingPrecedence::Locked;
    let prec_tag = match resolved.precedence {
        SettingPrecedence::Locked => "LOCK",
        SettingPrecedence::ExplicitClient => "USR",
        SettingPrecedence::ServerOverride => "SRV",
        SettingPrecedence::Conditional => "AUTO",
        SettingPrecedence::ServerDefault => "DEF",
    };

    let focused = aura.focused_id == Some(id.as_str());
    let hovered = aura.state.hovered_id.as_deref() == Some(id.as_str());
    let hover_t = aura.hover_t(canvas, &id);
    let slide_t = aura.toggle_t(canvas, key, active);

    let (base_top, base_bot) = if active {
        (
            aura.theme.chip_active_top.blend_over(aura.theme.card_top),
            aura.theme.chip_active_bot.blend_over(aura.theme.card_bot),
        )
    } else {
        (aura.theme.card_top, aura.theme.card_bot)
    };
    let top_fill = ui_kit::lerp_color(
        base_top,
        aura.theme.chip_active_top.blend_over(base_top),
        hover_t * 0.45,
    );
    let bot_fill = ui_kit::lerp_color(
        base_bot,
        aura.theme.chip_active_bot.blend_over(base_bot),
        hover_t * 0.45,
    );
    let bg_solid = top_fill.lerp(bot_fill, 0.5).blend_over(parent_bg);
    let fg = best_ink(bg_solid, aura.palette);

    if canvas.is_gpu() && focused {
        canvas.focus_glow(rect, 11.0, 7.0, aura.palette.focus_halo.with_alpha(150));
    }
    let border = if focused {
        aura.palette.focus_halo
    } else if active {
        aura.theme.active_border
    } else {
        ui_kit::lerp_color(aura.theme.border, aura.theme.active_border, hover_t * 0.6)
    };
    ui_kit::glass_panel(
        canvas,
        rect,
        11.0,
        top_fill,
        bot_fill,
        border,
        aura.theme.specular_alpha / 3,
        Color::TRANSPARENT,
    );
    if focused {
        canvas.outline(rect, 11.0, 2.0, border);
    }

    let raw_lbl = clean_control_label(aura.translator.tl(spec.label_key));
    let pad_x = 10.0;
    let prec_w = 38.0;
    let prec_h = 18.0;
    let prec_x = rect[0] + rect[2] - pad_x - prec_w;
    let sw_w = 40.0;
    let sw_h = 22.0;
    let sw_x = prec_x - sw_w - 8.0;
    let sw_y = rect[1] + (rect[3] - sw_h) * 0.5;

    ui_kit::toggle_switch_animated(
        canvas,
        [sw_x, sw_y, sw_w, sw_h],
        slide_t,
        PEARL_ROSE,
        PEARL_VIOLET,
        aura.theme.recessed,
        focused,
        hovered,
    );

    let lbl_w = (sw_x - (rect[0] + pad_x) - 8.0).max(24.0);
    let fit_lbl = canvas.fit_text_face(Face::Regular, 12.0, &raw_lbl, lbl_w);
    let _ = canvas.text_clipped_face(
        [
            rect[0] + pad_x,
            rect[1] + (rect[3] - 16.0) * 0.5,
            lbl_w,
            16.0,
        ],
        12.0,
        Face::Regular,
        fg,
        TextAlign::Left,
        &fit_lbl,
    );
    draw_precedence_pill(
        canvas,
        aura,
        bg_solid,
        [prec_x, rect[1] + (rect[3] - prec_h) * 0.5, prec_w, prec_h],
        prec_tag,
        locked,
    );

    canvas.tag_element(
        &id,
        ElementRole::Toggle,
        &raw_lbl,
        rect,
        focused,
        !locked,
        Some(fg),
        Some(bg_solid),
    );
}

/// Draws a standalone animated toggle row (such as `gamepad:touch_toggle` or
/// `gamepad:rumble_toggle`) using [`ui_kit::toggle_switch_animated`].
#[expect(
    clippy::too_many_arguments,
    reason = "internal helper renders animated toggle row with semantic id, spring key, label, and state"
)]
fn draw_animated_simple_toggle_row(
    canvas: &mut Canvas,
    aura: &AuraCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
    id: &str,
    spring_key: &str,
    label: &str,
    active: bool,
) {
    let focused = aura.focused_id == Some(id);
    let hovered = aura.state.hovered_id.as_deref() == Some(id);
    let hover_t = aura.hover_t(canvas, id);
    let slide_t = aura.toggle_t(canvas, spring_key, active);

    let (base_top, base_bot) = if active {
        (
            aura.theme.chip_active_top.blend_over(aura.theme.card_top),
            aura.theme.chip_active_bot.blend_over(aura.theme.card_bot),
        )
    } else {
        (aura.theme.card_top, aura.theme.card_bot)
    };
    let top_fill = ui_kit::lerp_color(
        base_top,
        aura.theme.chip_active_top.blend_over(base_top),
        hover_t * 0.45,
    );
    let bot_fill = ui_kit::lerp_color(
        base_bot,
        aura.theme.chip_active_bot.blend_over(base_bot),
        hover_t * 0.45,
    );
    let bg_solid = top_fill.lerp(bot_fill, 0.5).blend_over(parent_bg);
    let fg = best_ink(bg_solid, aura.palette);

    if canvas.is_gpu() && focused {
        canvas.focus_glow(rect, 11.0, 7.0, aura.palette.focus_halo.with_alpha(150));
    }
    let border = if focused {
        aura.palette.focus_halo
    } else if active {
        aura.theme.active_border
    } else {
        ui_kit::lerp_color(aura.theme.border, aura.theme.active_border, hover_t * 0.6)
    };
    ui_kit::glass_panel(
        canvas,
        rect,
        11.0,
        top_fill,
        bot_fill,
        border,
        aura.theme.specular_alpha / 3,
        Color::TRANSPARENT,
    );
    if focused {
        canvas.outline(rect, 11.0, 2.0, border);
    }

    let pad_x = 10.0;
    let sw_w = 40.0;
    let sw_h = 22.0;
    let sw_x = rect[0] + rect[2] - pad_x - sw_w;
    let sw_y = rect[1] + (rect[3] - sw_h) * 0.5;
    ui_kit::toggle_switch_animated(
        canvas,
        [sw_x, sw_y, sw_w, sw_h],
        slide_t,
        PEARL_ROSE,
        PEARL_VIOLET,
        aura.theme.recessed,
        focused,
        hovered,
    );

    let lbl_w = (sw_x - (rect[0] + pad_x) - 8.0).max(24.0);
    let fit_lbl = canvas.fit_text_face(Face::Regular, 12.0, label, lbl_w);
    let _ = canvas.text_clipped_face(
        [
            rect[0] + pad_x,
            rect[1] + (rect[3] - 16.0) * 0.5,
            lbl_w,
            16.0,
        ],
        12.0,
        Face::Regular,
        fg,
        TextAlign::Left,
        &fit_lbl,
    );

    canvas.tag_element(
        id,
        ElementRole::Toggle,
        label,
        rect,
        focused,
        true,
        Some(fg),
        Some(bg_solid),
    );
}

/// Draws the iridescent pearl-gradient CTA pill button (`Tune Manually` / `Hide Controls`).
fn draw_pearl_cta_button(
    canvas: &mut Canvas,
    aura: &AuraCtx<'_>,
    rect: [f32; 4],
    id: &str,
    label: &str,
    active: bool,
) {
    let focused = aura.focused_id == Some(id);
    let hover_t = aura.hover_t(canvas, id);
    let radius = if rect[3] >= 44.0 { 12.0 } else { 10.0 };
    if canvas.is_gpu() {
        let glow_a = if focused {
            155
        } else {
            78 + scale_u8(54, hover_t)
        };
        canvas.focus_glow(
            rect,
            radius,
            if focused { 10.0 } else { 7.0 },
            PEARL_ROSE.with_alpha(glow_a),
        );
    }
    canvas.grad_h(rect, radius, PEARL_ROSE, PEARL_AQUA);
    if focused || active {
        canvas.outline(
            rect,
            radius,
            if focused { 2.0 } else { 1.5 },
            if focused {
                aura.palette.focus_halo
            } else {
                Color::WHITE.with_alpha(180)
            },
        );
    }

    let font_sz = if rect[3] >= 44.0 { 13.0 } else { 12.0 };
    let tw = (rect[2] - 14.0).max(16.0);
    let fit = canvas.fit_text_face(Face::Bold, font_sz, label, tw);
    let _ = canvas.text_clipped_face(
        [rect[0] + 7.0, rect[1], tw, rect[3]],
        font_sz,
        Face::Bold,
        PEARL_INK,
        TextAlign::Center,
        &fit,
    );

    canvas.tag_element(
        id,
        ElementRole::Button,
        label,
        rect,
        focused,
        true,
        Some(PEARL_INK),
        Some(PEARL_ROSE.lerp(PEARL_AQUA, 0.5)),
    );
}

/// Draws a rounded close (`X`) icon button with crisp Phosphor `CLOSE` glyph.
fn draw_icon_close_button(
    canvas: &mut Canvas,
    aura: &AuraCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
    id: &str,
) {
    let focused = aura.focused_id == Some(id);
    let hover_t = aura.hover_t(canvas, id);
    let radius = (rect[3] * 0.34).clamp(9.0, 14.0);
    let fill = ui_kit::lerp_color(
        aura.theme.chip_bg,
        aura.theme
            .rose_danger
            .with_alpha(58)
            .blend_over(aura.theme.chip_bg),
        hover_t * 0.65,
    );
    let bg_solid = fill.blend_over(parent_bg);
    let fg = best_ink(bg_solid, aura.palette);
    if canvas.is_gpu() && focused {
        canvas.focus_glow(rect, radius, 8.0, aura.palette.focus_halo.with_alpha(150));
    }
    canvas.rounded_rect(rect, radius, fill);
    canvas.outline(
        rect,
        radius,
        if focused { 2.0 } else { 1.0 },
        if focused {
            aura.palette.focus_halo
        } else {
            ui_kit::lerp_color(aura.theme.border, aura.theme.border_strong, hover_t)
        },
    );
    canvas.icon(rect, 15.0, icon::CLOSE, fg);
    canvas.tag_element(
        id,
        ElementRole::Button,
        "Close",
        rect,
        focused,
        true,
        Some(fg),
        Some(bg_solid),
    );
}

/// Draws a terse monospaced setting precedence pill (`USR`/`SRV`/`AUTO`/`DEF`/`LOCK`).
fn draw_precedence_pill(
    canvas: &mut Canvas,
    aura: &AuraCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
    tag: &str,
    locked: bool,
) {
    let pill_bg_raw = if locked {
        aura.theme.amber.with_alpha(48)
    } else {
        aura.theme.recessed
    };
    let pill_bg = pill_bg_raw.blend_over(parent_bg);
    let pill_fg = if locked && aura.theme.amber.contrast_ratio(pill_bg) >= 4.5 {
        aura.theme.amber
    } else {
        best_muted_ink(pill_bg, &aura.theme, aura.palette)
    };
    ui_kit::badge_pill(
        canvas,
        rect,
        tag,
        pill_fg,
        pill_bg_raw,
        if locked {
            aura.theme.amber.with_alpha(120)
        } else {
            aura.theme.border
        },
    );
}

/// Interactive pill/chip specification for uniform AURA button rows.
struct ChipSpec<'a> {
    id: &'a str,
    role: ElementRole,
    label: String,
    icon_glyph: Option<&'static str>,
    active: bool,
    danger: bool,
    dot_color: Option<Color>,
}

/// Workspace Dock tile specification.
struct DockSpec {
    id: &'static str,
    label: String,
    glyph: &'static str,
    danger: bool,
}

/// Lays out `items` evenly across `rect` with explicit `gap` spacing and zero overlap.
fn draw_chip_row(
    canvas: &mut Canvas,
    aura: &AuraCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
    gap: f32,
    items: &[ChipSpec<'_>],
) {
    if items.is_empty() {
        return;
    }
    let count = items.len();
    let item_w = (rect[2] - gap * ((count - 1) as f32)) / (count as f32);
    for (idx, item) in items.iter().enumerate() {
        let x = rect[0] + (idx as f32) * (item_w + gap);
        draw_glass_chip(canvas, aura, parent_bg, [x, rect[1], item_w, rect[3]], item);
    }
}

/// Draws a single frosted glass pill/chip button with smooth GPU hover bloom and optional status
/// dot or Phosphor icon.
fn draw_glass_chip(
    canvas: &mut Canvas,
    aura: &AuraCtx<'_>,
    parent_bg: Color,
    rect: [f32; 4],
    spec: &ChipSpec<'_>,
) {
    let focused = aura.focused_id == Some(spec.id);
    let hover_t = aura.hover_t(canvas, spec.id);
    let radius = if spec.dot_color.is_some() && rect[3] <= 34.0 {
        rect[3] * 0.5
    } else {
        10.0
    };
    let (base_top, base_bot) = if spec.danger {
        let d = aura.theme.rose_danger.with_alpha(52);
        (
            d.blend_over(aura.theme.chip_bg),
            d.blend_over(aura.theme.card_bot),
        )
    } else if spec.active {
        (
            aura.theme.chip_active_top.blend_over(aura.theme.chip_bg),
            aura.theme.chip_active_bot.blend_over(aura.theme.card_bot),
        )
    } else {
        (aura.theme.chip_bg, aura.theme.card_bot)
    };
    let fill_top = ui_kit::lerp_color(
        base_top,
        aura.theme.chip_active_top.blend_over(base_top),
        hover_t * 0.55,
    );
    let fill_bot = ui_kit::lerp_color(
        base_bot,
        aura.theme.chip_active_bot.blend_over(base_bot),
        hover_t * 0.55,
    );
    let bg_solid = fill_top.lerp(fill_bot, 0.5).blend_over(parent_bg);
    let fg = if spec.danger && aura.theme.rose_danger.contrast_ratio(bg_solid) >= 4.5 {
        aura.theme.rose_danger
    } else if spec.active && aura.theme.accent_ink.contrast_ratio(bg_solid) >= 4.5 {
        aura.theme.accent_ink
    } else {
        best_ink(bg_solid, aura.palette)
    };

    if canvas.is_gpu() {
        if focused {
            canvas.focus_glow(rect, radius, 8.0, aura.palette.focus_halo.with_alpha(150));
        } else if hover_t > 0.02 {
            canvas.focus_glow(
                rect,
                radius,
                5.0,
                PEARL_VIOLET.with_alpha(scale_u8(62, hover_t)),
            );
        }
    }
    let border = if focused {
        aura.palette.focus_halo
    } else if spec.danger {
        aura.theme.rose_danger.with_alpha(160)
    } else if spec.active {
        aura.theme.active_border
    } else {
        ui_kit::lerp_color(aura.theme.border, aura.theme.active_border, hover_t * 0.7)
    };
    canvas.grad_v(rect, radius, fill_top, fill_bot);
    canvas.outline(rect, radius, if focused { 2.0 } else { 1.0 }, border);

    let font_sz = if rect[3] >= 44.0 {
        11.5
    } else if rect[3] <= 27.0 {
        10.0
    } else {
        11.0
    };
    let pad_x = 5.0;
    let face = if spec.active {
        Face::Bold
    } else {
        Face::Regular
    };
    let show_deco = rect[2] >= 54.0;

    if let Some(dot_col) = spec.dot_color.filter(|_| show_deco) {
        let dot_r = 3.0;
        let max_txt = (rect[2] - pad_x * 2.0 - dot_r * 2.0 - 5.0).max(8.0);
        let fit = canvas.fit_text_face(face, font_sz, &spec.label, max_txt);
        let (tw, _) = canvas.measure_text_face(face, font_sz, &fit);
        let total = dot_r * 2.0 + 5.0 + tw;
        let sx = rect[0] + ((rect[2] - total) * 0.5).max(pad_x);
        let cy = rect[1] + rect[3] * 0.5;
        if canvas.is_gpu() && spec.active {
            canvas.radial_glow([sx + dot_r, cy], 7.0, dot_col.with_alpha(115));
        }
        canvas.circle([sx + dot_r, cy], dot_r, dot_col);
        let tx = sx + dot_r * 2.0 + 5.0;
        let _ = canvas.text_clipped_face(
            [
                tx,
                rect[1],
                (rect[0] + rect[2] - tx - 3.0).max(8.0),
                rect[3],
            ],
            font_sz,
            face,
            fg,
            TextAlign::Left,
            &fit,
        );
    } else if let Some(glyph) = spec.icon_glyph.filter(|_| show_deco && rect[2] >= 68.0) {
        let ico_w = 13.0;
        let max_txt = (rect[2] - pad_x * 2.0 - ico_w - 4.0).max(8.0);
        let fit = canvas.fit_text_face(face, font_sz, &spec.label, max_txt);
        let (tw, _) = canvas.measure_text_face(face, font_sz, &fit);
        let total = ico_w + 4.0 + tw;
        let sx = rect[0] + ((rect[2] - total) * 0.5).max(pad_x);
        canvas.icon([sx, rect[1], ico_w, rect[3]], 12.5, glyph, fg);
        let tx = sx + ico_w + 4.0;
        let _ = canvas.text_clipped_face(
            [
                tx,
                rect[1],
                (rect[0] + rect[2] - tx - 3.0).max(8.0),
                rect[3],
            ],
            font_sz,
            face,
            fg,
            TextAlign::Left,
            &fit,
        );
    } else {
        let avail = (rect[2] - pad_x * 2.0).max(8.0);
        let fit = canvas.fit_text_face(face, font_sz, &spec.label, avail);
        let _ = canvas.text_clipped_face(
            [rect[0] + pad_x, rect[1], avail, rect[3]],
            font_sz,
            face,
            fg,
            TextAlign::Center,
            &fit,
        );
    }

    canvas.tag_element(
        spec.id,
        spec.role,
        &spec.label,
        rect,
        focused,
        true,
        Some(fg),
        Some(bg_solid),
    );
}

/// Builds the capability-gated quick stream toggle pills (`stream:video` .. `stream:gamepad`).
fn stream_toggle_specs(
    state: &UiState,
    ctx: &ConditionalContext,
    theme: &AuraTheme,
    r: RenderableFlags,
) -> Vec<ChipSpec<'static>> {
    let dot = |on: bool| -> Color { if on { theme.emerald } else { theme.text_muted } };
    let mut out = Vec::with_capacity(5);
    if r.video_toggle {
        let vid = setting_bool(state, ctx, "video_enabled", true);
        out.push(ChipSpec {
            id: "stream:video",
            role: ElementRole::Toggle,
            label: "Video".to_owned(),
            icon_glyph: None,
            active: vid,
            danger: false,
            dot_color: Some(dot(vid)),
        });
    }
    if !r.is_secondary_display {
        if r.audio_toggle {
            let aud = setting_bool(state, ctx, "audio_enabled", true);
            out.push(ChipSpec {
                id: "stream:audio",
                role: ElementRole::Toggle,
                label: "Audio".to_owned(),
                icon_glyph: None,
                active: aud,
                danger: false,
                dot_color: Some(dot(aud)),
            });
        }
        if r.microphone_toggle {
            let mic = setting_bool(state, ctx, "microphone_enabled", false);
            out.push(ChipSpec {
                id: "stream:microphone",
                role: ElementRole::Toggle,
                label: "Mic".to_owned(),
                icon_glyph: None,
                active: mic,
                danger: false,
                dot_color: Some(dot(mic)),
            });
        }
        if r.webcam_toggle {
            let cam = setting_bool(state, ctx, "webcam_enabled", false);
            out.push(ChipSpec {
                id: "stream:webcam",
                role: ElementRole::Toggle,
                label: "Cam".to_owned(),
                icon_glyph: None,
                active: cam,
                danger: false,
                dot_color: Some(dot(cam)),
            });
        }
        if r.gamepad_toggle {
            let pad = setting_bool(state, ctx, "gamepad_enabled", true);
            out.push(ChipSpec {
                id: "stream:gamepad",
                role: ElementRole::Toggle,
                label: "Pad".to_owned(),
                icon_glyph: None,
                active: pad,
                danger: false,
                dot_color: Some(dot(pad)),
            });
        }
    }
    out
}

/// Formats the live session subtitle from `state.stream_info` and active transport.
fn session_subtitle(state: &UiState, verbose: bool) -> String {
    let display = if state.is_secondary_display {
        "Display 2"
    } else {
        "Display 1"
    };
    let transport = match state.snapshot.transport {
        TransportKind::WebSockets => "WebSockets",
        TransportKind::WebRtc => "WebRTC",
    };
    let mut parts = vec![display.to_owned()];
    if !state.stream_info.backend.trim().is_empty() {
        parts.push(title_case_backend(state.stream_info.backend.trim()));
    }
    if verbose && state.stream_info.zero_copy {
        parts.push("Zero-Copy".to_owned());
    }
    parts.push(transport.to_owned());
    parts.join(" · ")
}

/// Formats a display backend identifier (`"wayland"` -> `"Wayland"`, `"x11"` -> `"X11"`).
fn title_case_backend(raw: &str) -> String {
    if raw.eq_ignore_ascii_case("x11") {
        "X11".to_owned()
    } else if raw.eq_ignore_ascii_case("wayland") {
        "Wayland".to_owned()
    } else {
        let mut chars = raw.chars();
        match chars.next() {
            Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
            None => String::new(),
        }
    }
}

/// Builds the active encoder badge from `state.stream_info` or the resolved `encoder` setting.
fn active_encoder_badge(state: &UiState, ctx: &ConditionalContext) -> String {
    let base = if !state.stream_info.encoder_name.trim().is_empty() {
        state.stream_info.encoder_name.trim().to_owned()
    } else {
        let resolved = state.settings.resolve("encoder", ctx);
        let raw = resolved.value.as_str().unwrap_or("h264enc");
        format_encoder_short(raw).to_owned()
    };
    if state.stream_info.hardware_encode {
        format!("{base} HW")
    } else {
        base
    }
}

/// Formats a Selkies encoder identifier into a human-readable label.
fn format_encoder_name(enc: &str) -> String {
    match enc {
        "h264enc" | "x264enc" => "H.264".to_owned(),
        "h265enc" => "H.265 / HEVC".to_owned(),
        "av1enc" => "AV1".to_owned(),
        "vp9enc" => "VP9".to_owned(),
        "vp8enc" => "VP8".to_owned(),
        "jpeg" => "JPEG Stripes".to_owned(),
        other => other.to_owned(),
    }
}

/// Formats a Selkies encoder identifier into a concise chip label.
fn format_encoder_short(enc: &str) -> &str {
    match enc {
        "h264enc" | "x264enc" => "H.264",
        "h265enc" => "H.265",
        "av1enc" => "AV1",
        "vp9enc" => "VP9",
        "vp8enc" => "VP8",
        "jpeg" => "JPEG",
        other => other,
    }
}

/// Returns a concise label for the selected audio device or `fallback` when default/unset.
fn short_audio_device_label(
    devices: &[crate::state::AudioDeviceEntry],
    selected_id: &str,
    fallback: &str,
) -> String {
    if selected_id.is_empty() || selected_id == "default" {
        return fallback.to_owned();
    }
    devices
        .iter()
        .find(|d| d.id == selected_id)
        .map(|d| {
            if d.label.trim().is_empty() {
                d.id.clone()
            } else {
                d.label.trim().to_owned()
            }
        })
        .unwrap_or_else(|| fallback.to_owned())
}

/// Formats seconds as `m:ss` for live MPRIS playback timelines.
fn format_mm_ss(secs: f32) -> String {
    let clamped = if secs.is_finite() && secs > 0.0 {
        secs.round() as u32
    } else {
        0
    };
    let mins = clamped / 60;
    let rem = clamped % 60;
    format!("{mins}:{rem:02}")
}

/// Formats the desktop Hero card Stats HUD toggle label.
const fn stats_hud_label(mode: StatsOverlayMode) -> &'static str {
    match mode {
        StatsOverlayMode::Off => "Stats HUD: Off",
        StatsOverlayMode::CompactStrip => "Stats HUD: Strip",
        StatsOverlayMode::FullPanel => "Stats HUD: Full",
    }
}

/// Formats a compact Stats HUD label for narrow mobile rows.
const fn stats_hud_short_label(mode: StatsOverlayMode) -> &'static str {
    match mode {
        StatsOverlayMode::Off => "HUD: Off",
        StatsOverlayMode::CompactStrip => "HUD: Strip",
        StatsOverlayMode::FullPanel => "HUD: Full",
    }
}

/// Builds the expanded activator capsule text (`"Selkies · 60 fps"`, never naming the theme).
fn activator_capsule_label(state: &UiState) -> String {
    let title = state.app_title();
    if state.recording.active {
        return format!("{title} · REC");
    }
    let fps = state
        .telemetry
        .latest()
        .map_or(state.snapshot.telemetry.fps, |s| s.fps);
    match state.snapshot.status {
        ConnectionStatus::Connected if fps > 0.5 => format!("{title} · {fps:.0} fps"),
        ConnectionStatus::Connected => format!("{title} · Live"),
        ConnectionStatus::Connecting => format!("{title} · Linking"),
        ConnectionStatus::Reconnecting => format!("{title} · Retry"),
        ConnectionStatus::Failed => format!("{title} · Offline"),
        ConnectionStatus::Disconnected => title.to_owned(),
    }
}

/// Selects a Phosphor icon for `preset` based on its identifier or slot index.
fn preset_icon(preset: &QualityPreset, idx: usize) -> &'static str {
    let lower = preset.id.to_ascii_lowercase();
    if lower.contains("crisp") || lower.contains("text") {
        icon::SPARKLE
    } else if lower.contains("balanc") {
        icon::SLIDERS
    } else if lower.contains("cinema") || lower.contains("hdr") || lower.contains("10bit") {
        icon::PLAY
    } else if lower.contains("low") || lower.contains("travel") || lower.contains("saver") {
        icon::WIFI
    } else {
        const FALLBACK: [&str; 4] = [icon::SPARKLE, icon::SLIDERS, icon::PLAY, icon::WIFI];
        FALLBACK[idx % FALLBACK.len()]
    }
}

/// Formats a terse monospaced spec footer for `preset`.
fn preset_spec_footer(preset: &QualityPreset) -> String {
    let mut parts = Vec::new();
    if preset.chroma_444 == Some(true) {
        parts.push("4:4:4".to_owned());
    } else if preset.ten_bit == Some(true) {
        parts.push("10-Bit".to_owned());
    }
    if let Some(kbps) = preset.video_bitrate_kbps {
        if kbps >= 1000 {
            let mbps = (kbps as f32) / 1000.0;
            if (mbps - mbps.round()).abs() < 0.05 {
                parts.push(format!("{mbps:.0}M"));
            } else {
                parts.push(format!("{mbps:.1}M"));
            }
        } else {
            parts.push(format!("{kbps}k"));
        }
    }
    if let Some(crf) = preset.crf
        && parts.len() < 3
    {
        parts.push(format!("CRF {crf}"));
    }
    if let Some(fps) = preset.framerate
        && parts.len() < 3
    {
        parts.push(format!("{fps}fps"));
    }
    if parts.is_empty() {
        "Custom Profile".to_owned()
    } else {
        parts.join(" · ")
    }
}

/// Strips the `"Placeholder default: "` prefix from built-in preset summaries for clean cards.
fn clean_preset_summary(raw: &str) -> String {
    if let Some(rest) = raw.strip_prefix("Placeholder default:") {
        let trimmed = rest.trim();
        let mut chars = trimmed.chars();
        if let Some(first) = chars.next() {
            let mut out = String::with_capacity(trimmed.len());
            out.extend(first.to_uppercase());
            out.push_str(chars.as_str());
            return out;
        }
    }
    raw.to_owned()
}

/// Word-wraps `text` into up to two lines strictly fitting within `max_w` logical pixels.
fn wrap_two_lines(
    canvas: &Canvas,
    face: Face,
    size: f32,
    text: &str,
    max_w: f32,
) -> (String, Option<String>) {
    if canvas.measure_text_face(face, size, text).0 <= max_w {
        return (text.to_owned(), None);
    }
    let mut line1 = String::new();
    let mut rest_idx = text.len();
    for word in text.split_whitespace() {
        let candidate = if line1.is_empty() {
            word.to_owned()
        } else {
            format!("{line1} {word}")
        };
        if canvas.measure_text_face(face, size, &candidate).0 <= max_w {
            line1 = candidate;
        } else {
            if let Some(pos) = text.find(word) {
                rest_idx = pos;
            }
            break;
        }
    }
    if line1.is_empty() {
        return (canvas.fit_text_face(face, size, text, max_w), None);
    }
    let remaining = text[rest_idx..].trim();
    if remaining.is_empty() || remaining == line1 {
        return (line1, None);
    }
    let line2 = canvas.fit_text_face(face, size, remaining, max_w);
    (line1, Some(line2))
}

/// Builds the uppercase right-side active preset badge for the Experience Profiles kicker.
fn active_preset_kicker_tag(state: &UiState) -> Option<String> {
    let active_id = state.active_preset_id.as_deref()?;
    let label = state
        .presets
        .find(active_id)
        .map_or(active_id, |p| p.label.as_str());
    Some(format!("{} ACTIVE", label.to_ascii_uppercase()))
}

/// Maps connection status and FPS to a calm status headline (never naming the theme).
fn connection_headline(state: &UiState, fps: f32) -> &'static str {
    match state.snapshot.status {
        ConnectionStatus::Connected => {
            if fps >= 45.0 && state.snapshot.telemetry.packet_loss_pct < 1.5 {
                "Crystal Clear"
            } else {
                "Steady Link"
            }
        }
        ConnectionStatus::Connecting => "Connecting",
        ConnectionStatus::Reconnecting => "Reconnecting",
        ConnectionStatus::Failed => "Connection Lost",
        ConnectionStatus::Disconnected => "Ready",
    }
}

/// Maps a `0..=100` translucency percentage aligned with `set:translucency:0..3` (`100`, `88`,
/// `76`, `64`) to one of the four [`Translucency`] tiers.
fn translucency_tier(pct: u8) -> Translucency {
    match pct {
        94..=u8::MAX => Translucency::Opaque,
        82..=93 => Translucency::Subtle,
        70..=81 => Translucency::Balanced,
        _ => Translucency::Airy,
    }
}

/// Returns the semantic element ID for switching to `shell`.
fn shell_button_id(shell: UiShellId) -> &'static str {
    match shell {
        UiShellId::Tactile => "shell:tactile",
        UiShellId::Aura => "shell:aura",
        UiShellId::Vector01 => "shell:vector01",
        UiShellId::Pulse => "shell:pulse",
    }
}

/// Returns the localized short name of `shell` for the Theme Switcher.
fn shell_display_name(shell: UiShellId, translator: &Translator) -> String {
    let key = match shell {
        UiShellId::Tactile => "shell.tactile",
        UiShellId::Aura => "shell.aura",
        UiShellId::Vector01 => "shell.vector01",
        UiShellId::Pulse => "shell.pulse",
    };
    translator.tl(key)
}

/// Returns a concise theme name for compact inline switcher strips.
fn shell_short_name(shell: UiShellId) -> &'static str {
    match shell {
        UiShellId::Tactile => "Tactile",
        UiShellId::Aura => "Aura",
        UiShellId::Vector01 => "Vec-01",
        UiShellId::Pulse => "Pulse",
    }
}

/// Picks a concise tab label using English short names or localized `Translator` lookups.
fn terse_tab_label(translator: &Translator, en_short: &str, key: &str) -> String {
    if translator.locale() == Locale::En {
        en_short.to_owned()
    } else {
        translator.tl(key)
    }
}

/// Maps connection status to AURA's semantic indicator color.
fn status_color(status: ConnectionStatus, theme: &AuraTheme) -> Color {
    match status {
        ConnectionStatus::Connected => theme.emerald,
        ConnectionStatus::Connecting | ConnectionStatus::Reconnecting => theme.amber,
        ConnectionStatus::Failed => theme.rose_danger,
        ConnectionStatus::Disconnected => theme.accent_ink,
    }
}

/// Builds a [`ConditionalContext`] snapshot from `state`.
fn conditional_ctx(state: &UiState) -> ConditionalContext {
    ConditionalContext {
        width: state.snapshot.telemetry.width.max(1280),
        height: state.snapshot.telemetry.height.max(720),
        transport: state.snapshot.transport,
        ..ConditionalContext::default()
    }
}

/// Resolves a boolean setting value with `default` fallback.
fn setting_bool(state: &UiState, ctx: &ConditionalContext, key: &str, default: bool) -> bool {
    state
        .settings
        .resolve(key, ctx)
        .value
        .as_bool()
        .unwrap_or(default)
}

/// Resolves a numeric setting value with `default` fallback.
fn setting_f32(state: &UiState, ctx: &ConditionalContext, key: &str, default: f32) -> f32 {
    state
        .settings
        .resolve(key, ctx)
        .value
        .as_f64()
        .map_or(default, |v| v as f32)
}

/// Strips `{placeholder}` template segments from i18n labels for crisp compact rows.
fn clean_control_label(raw: String) -> String {
    let Some(idx) = raw.find('(') else {
        return raw;
    };
    if raw[idx..].contains('{') {
        raw[..idx].trim_end().to_owned()
    } else {
        raw
    }
}

/// Scales a `u8` alpha byte by `factor` clamped to `[0.0, 1.0]`.
fn scale_u8(val: u8, factor: f32) -> u8 {
    (f32::from(val) * factor.clamp(0.0, 1.0))
        .round()
        .clamp(0.0, 255.0) as u8
}

/// Selects WCAG AA (`>= 4.5`) primary foreground ink against opaque `bg`.
fn best_ink(bg: Color, palette: &ShellPalette) -> Color {
    if palette.text_primary.contrast_ratio(bg) >= 4.5 {
        return palette.text_primary;
    }
    if Color::WHITE.contrast_ratio(bg) >= Color::BLACK.contrast_ratio(bg) {
        Color::WHITE
    } else {
        Color::BLACK
    }
}

/// Selects WCAG AA (`>= 4.5`) secondary/muted ink against opaque `bg`, falling back to
/// [`best_ink`] when contrast would dip below 4.5.
fn best_muted_ink(bg: Color, theme: &AuraTheme, palette: &ShellPalette) -> Color {
    if theme.text_muted.contrast_ratio(bg) >= 4.5 {
        theme.text_muted
    } else {
        best_ink(bg, palette)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::agent::AgentHost;
    use crate::contract::{ClientCapabilities, ShellPolicy};
    use crate::input::ViewportPreset;
    use crate::runtime::{HitResult, SelkiesUi};
    use crate::settings::ServerSettingState;
    use crate::state::{GamepadSnapshot, StreamPipelineInfo};

    fn aura_demo(locked_policy: bool) -> SelkiesUi {
        let mut ui = SelkiesUi::demo_desktop();
        ui.state.shell_policy = if locked_policy {
            ShellPolicy::locked(UiShellId::Aura)
        } else {
            ShellPolicy::allow_all(UiShellId::Aura)
        };
        ui.state.active_shell = UiShellId::Aura;
        ui.state.snapshot.active_shell = UiShellId::Aura;
        ui.state.stream_info = StreamPipelineInfo {
            backend: "wayland".to_owned(),
            capture: "pipewire".to_owned(),
            zero_copy: true,
            encoder_name: "nvenc_h265".to_owned(),
            hardware_encode: true,
            decoder_name: "WebCodecs H.265".to_owned(),
            hardware_decode: true,
            gpu_name: "RTX".to_owned(),
            resolution_label: "1920x1080 @ 60 Hz".to_owned(),
        };
        ui
    }

    #[test]
    fn aura_brands_as_selkies_and_never_exposes_theme_name_in_header_or_activator() {
        let mut ui = aura_demo(true);
        ui.state.dashboard_open = false;
        ui.state.motion.open_spring.snap(0.0);
        ui.metrics = ViewportPreset::Desktop1080p.metrics();

        let idle_tree = ui.inspect();
        let act = idle_tree.find_id("activator").expect("activator element");
        assert_eq!(act.role, ElementRole::Button);
        assert_eq!(act.region, Some(RegionKind::Osd));
        assert!(
            act.label.contains("Selkies"),
            "activator must brand as Selkies: {}",
            act.label
        );
        assert!(
            !act.label.to_ascii_uppercase().contains("AURA"),
            "activator must never mention AURA: {}",
            act.label
        );
        // Tiny resting 26x26 orb on desktop.
        assert!((act.rect[2] - 26.0).abs() < 0.5, "width={}", act.rect[2]);
        assert!((act.rect[3] - 26.0).abs() < 0.5, "height={}", act.rect[3]);

        // Hover blooms orb into ~142x34 capsule.
        ui.state.hovered_id = Some("activator".to_owned());
        let hover_tree = ui.inspect();
        let hover_act = hover_tree.find_id("activator").expect("hovered activator");
        assert!((hover_act.rect[2] - 142.0).abs() < 0.5);
        assert!((hover_act.rect[3] - 34.0).abs() < 0.5);

        // Open dashboard: header title uses state.app_title() ("Selkies"), never "AURA", and
        // locked shell_policy hides all theme switcher chips.
        ui.state.dashboard_open = true;
        ui.state.motion.open_spring.snap(1.0);
        let open_tree = ui.inspect();
        let title = open_tree.find_id("selkies_title").expect("selkies_title");
        assert_eq!(title.label, "Selkies");
        assert!(
            !open_tree
                .elements
                .iter()
                .any(|el| el.label.eq_ignore_ascii_case("AURA") || el.id == "shell:aura"),
            "locked shell policy must never render AURA branding or shell switcher"
        );

        // Outside capsule clicks classify as BackdropDismiss.
        assert_eq!(ui.hit_test(12.0, 12.0), HitResult::BackdropDismiss);
    }

    #[test]
    fn aura_hides_fake_mpris_card_when_idle_and_wires_real_mpris_when_playing() {
        let mut ui = aura_demo(false);
        ui.state.dashboard_open = true;
        ui.state.media_player = None;
        ui.metrics = ViewportPreset::Desktop1080p.metrics();

        let no_media_tree = ui.inspect();
        assert!(no_media_tree.find_id("media:play").is_none());
        assert!(no_media_tree.find_id("media:pause").is_none());
        assert!(no_media_tree.find_id("media:next").is_none());
        assert!(no_media_tree.find_id("media:previous").is_none());
        assert!(
            !no_media_tree
                .elements
                .iter()
                .any(|el| el.label.contains("Remote MPRIS")),
            "must never render fake MPRIS text when media_player is None"
        );

        // Activate real MPRIS media player.
        ui.state.media_player = Some(MediaPlayerInfo {
            id: "spotify".to_owned(),
            state: "playing".to_owned(),
            title: "Nightcall".to_owned(),
            artist: "Kavinsky".to_owned(),
            can_next: true,
            can_previous: true,
            can_seek: true,
            length_secs: 258.0,
            position_secs: 64.0,
            ..Default::default()
        });
        let live_media_tree = ui.inspect();
        assert!(live_media_tree.find_id("media:previous").is_some());
        assert!(live_media_tree.find_id("media:pause").is_some());
        assert!(live_media_tree.find_id("media:next").is_some());
        assert!(live_media_tree.find_id("slider:media_seek").is_some());
        assert!(live_media_tree.lints().is_empty());
    }

    #[test]
    fn aura_wires_direct_selkies_controls_and_respects_renderable_flags() {
        let mut ui = aura_demo(false);
        ui.state.dashboard_open = true;
        ui.state.drawer_open = true;
        ui.state.active_tab = 0;
        ui.state.settings.set_server_setting(
            "enable_dual_mode",
            ServerSettingState {
                value: json!(true),
                ..Default::default()
            },
        );
        ui.state.settings.set_server_setting(
            "second_screen",
            ServerSettingState {
                value: json!(true),
                ..Default::default()
            },
        );
        ui.metrics = ViewportPreset::Desktop1080p.metrics();

        let tree = ui.inspect();
        // Direct translucency & stats overlay stops (zero blind +1 cycling).
        for i in 0..4 {
            assert!(
                tree.find_id(&format!("set:translucency:{i}")).is_some(),
                "missing set:translucency:{i}"
            );
        }
        for i in 0..3 {
            assert!(
                tree.find_id(&format!("set:stats_overlay:{i}")).is_some(),
                "missing set:stats_overlay:{i}"
            );
        }
        assert!(tree.find_id("translucency:cycle").is_none());

        // Direct encoder chips + encoder dropdown + transport + sliders in Tab 0.
        assert!(tree.find_id("dropdown:open:encoder").is_some());
        assert!(tree.find_id("set:encoder:h264enc").is_some());
        assert!(tree.find_id("set:transport:websockets").is_some());
        assert!(tree.find_id("set:transport:webrtc").is_some());
        assert!(tree.find_id("set:rate_control_mode:cbr").is_some());
        assert!(tree.find_id("control:video.framerate").is_some());
        assert!(tree.find_id("control:video.bitrate").is_some());
        assert!(tree.find_id("control:video.crf").is_some());
        assert!(tree.find_id("display2:open_picker").is_some());
        assert!(tree.find_id("files:open").is_some());
        assert!(tree.find_id("apps:open").is_some());
        assert!(tree.find_id("clipboard:copy_local").is_some());
        assert!(tree.find_id("share:copy:shared").is_some());
        // Recording hidden until server explicitly enables enable_recording.
        assert!(tree.find_id("recording:toggle").is_none());

        // Web client hides hub:open, modal:pair, and mode:seamless.
        ui.state.snapshot.capabilities = ClientCapabilities::web();
        let web_tree = ui.inspect();
        assert!(web_tree.find_id("hub:open").is_none());
        assert!(web_tree.find_id("modal:pair").is_none());
        assert!(web_tree.find_id("mode:seamless").is_none());

        // Tab 1: Display wires add-display, DPI/resolution dropdowns, and visibility-gated toggles.
        ui.state.active_tab = 1;
        ui.state.settings.set_server_setting(
            "anti_aliasing",
            ServerSettingState {
                value: json!(true),
                locked: true,
                ..Default::default()
            },
        );
        let display_tree = ui.inspect();
        assert!(display_tree.find_id("display2:open_picker").is_some());
        assert!(display_tree.find_id("dropdown:open:scaling_dpi").is_some());
        assert!(display_tree.find_id("dropdown:open:resolution").is_some());
        assert!(display_tree.find_id("control:display.hidpi").is_some());
        assert!(
            display_tree
                .find_id("control:display.anti_aliasing")
                .is_none(),
            "locked anti_aliasing must be hidden via is_setting_visible"
        );

        // Tab 2: Audio/Pad wires audio bitrate, device dropdowns, gamepad toggles & visualizer.
        ui.state.active_tab = 2;
        ui.state.live_gamepads.push(GamepadSnapshot {
            index: 0,
            name: "DualSense".to_owned(),
            ..Default::default()
        });
        let pad_tree = ui.inspect();
        assert!(pad_tree.find_id("control:audio.bitrate").is_some());
        assert!(pad_tree.find_id("dropdown:open:audio_input").is_some());
        assert!(pad_tree.find_id("dropdown:open:audio_output").is_some());
        assert!(pad_tree.find_id("gamepad:touch_toggle").is_some());
        assert!(pad_tree.find_id("gamepad:rumble_toggle").is_some());
        assert!(pad_tree.find_id("selkies_live_gamepad").is_some());
        assert!(pad_tree.lints().is_empty());

        // Tab 3: Stats wires floating HUD stops, sparkline, waterfall, and transport tiles.
        ui.state.active_tab = 3;
        ui.state.snapshot.transport = TransportKind::WebSockets;
        let ws_stats = ui.inspect();
        assert!(ws_stats.find_id("selkies_stats_sparkline").is_some());
        assert!(ws_stats.find_id("selkies_stats_waterfall").is_some());
        let ws_tile_count = ws_stats
            .elements
            .iter()
            .filter(|e| e.id.starts_with("stat:"))
            .count();
        assert_eq!(ws_tile_count, 12);

        ui.state.snapshot.transport = TransportKind::WebRtc;
        let rtc_stats = ui.inspect();
        let rtc_tile_count = rtc_stats
            .elements
            .iter()
            .filter(|e| e.id.starts_with("stat:"))
            .count();
        assert_eq!(rtc_tile_count, 16);
        assert!(rtc_stats.lints().is_empty());
    }

    #[test]
    fn aura_activator_respects_user_position_touch_sizing_and_recording_state() {
        let mut ui = aura_demo(true);
        ui.state.dashboard_open = false;
        ui.state.motion.open_spring.snap(0.0);
        ui.state.activator.user_positioned = true;
        ui.state.activator.x_frac = 0.85;
        ui.state.activator.y_frac = 0.80;
        ui.state.recording.active = true;

        ui.metrics = ViewportPreset::MobilePortrait.metrics();
        let tree = ui.inspect();
        let act = tree.find_id("activator").expect("touch activator");
        assert!(act.rect[2] >= 48.0 && act.rect[3] >= 48.0);
        assert!(act.label.contains("REC"));
        assert!(act.rect[0] > 200.0 && act.rect[1] > 400.0);
        assert!(tree.lints().is_empty());
    }

    #[test]
    fn aura_produces_zero_lints_across_all_viewports_modes_and_tiers() {
        for dark in [true, false] {
            for locked_policy in [false, true] {
                for (dashboard_open, drawer_open, tab) in [
                    (false, false, 0),
                    (true, false, 0),
                    (true, true, 0),
                    (true, true, 1),
                    (true, true, 2),
                    (true, true, 3),
                ] {
                    let mut ui = aura_demo(locked_policy);
                    ui.state.theme_dark = dark;
                    ui.state.dashboard_open = dashboard_open;
                    ui.state.drawer_open = drawer_open;
                    ui.state.active_tab = tab;
                    ui.state.motion.snap_to_flags(
                        dashboard_open,
                        drawer_open,
                        false,
                        false,
                        false,
                        tab,
                    );

                    for preset in ViewportPreset::ALL {
                        ui.metrics = preset.metrics();
                        let tree = ui.inspect();
                        let lints = tree.lints();
                        assert!(
                            lints.is_empty(),
                            "AURA lints on {preset:?} (dark={dark}, locked={locked_policy}, open={dashboard_open}, drawer={drawer_open}, tab={tab}): {lints:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn aura_maintains_full_four_way_gamepad_reachability_and_zero_dead_ends() {
        for (drawer_open, tab) in [(false, 0), (true, 0), (true, 1), (true, 2), (true, 3)] {
            let mut ui = aura_demo(false);
            ui.state.dashboard_open = true;
            ui.state.drawer_open = drawer_open;
            ui.state.active_tab = tab;
            ui.state
                .motion
                .snap_to_flags(true, drawer_open, false, false, false, tab);

            for preset in ViewportPreset::ALL {
                ui.metrics = preset.metrics();
                let report = ui.audit_nav();
                assert!(report.total_interactive > 0, "empty nav on {preset:?}");
                assert_eq!(
                    report.reachable, report.total_interactive,
                    "unreachable controls on {preset:?} (drawer={drawer_open}, tab={tab}): {report:?}"
                );
                assert!(
                    report.dead_ends.is_empty(),
                    "dead ends on {preset:?} (drawer={drawer_open}, tab={tab}): {report:?}"
                );
                assert_eq!(
                    report.direction_mismatches, 0,
                    "direction mismatches on {preset:?} (drawer={drawer_open}, tab={tab}): {report:?}"
                );
            }
        }
    }

    #[test]
    fn aura_animates_gpu_bloom_and_renders_clean_cpu_fallback() {
        let mut ui = aura_demo(false);
        ui.state.dashboard_open = true;
        ui.state.motion.open_spring.snap(0.0);
        ui.state.motion.open_spring.set_target(1.0);
        ui.metrics = ViewportPreset::Desktop720p.metrics();

        // Mid-transition GPU bloom renders smoothly.
        assert!(ui.tick(16, true));
        let mid_gpu = ui.draw_gpu();
        assert!(!mid_gpu.is_empty());

        // Settled GPU frame and CPU software fallback both render cleanly.
        ui.state.motion.open_spring.snap(1.0);
        let gpu = ui.draw_gpu();
        assert!(gpu.commands.len() > 60);

        let cpu = ui.draw_cpu();
        assert!(cpu.pixels.iter().any(|&b| b != 0));
    }
}
