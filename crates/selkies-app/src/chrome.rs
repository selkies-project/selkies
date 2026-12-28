/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Borderless desktop window chrome, 8-edge resize hit-testing, and zero-allocation frame
//! compositing into `softbuffer`'s `0x00RRGGBB` pixel buffer.
//!
//! Undecorated desktop windows (`with_decorations(false)`) keep full streaming pixels unobstructed
//! while revealing a sleek dark translucent floating top bar (`BAR_H = 34.0` logical px) whenever
//! the pointer enters the top hover trigger sliver (`TRIGGER_H = 10.0` logical px) or stays inside
//! the expanded bar. [`composite_frame`] merges letterboxed remote video, lossless PNG still-screen
//! overlays ([`StillOverlayCompositor`]), alpha-blended `selkies-ui` surfaces, and the hover-reveal
//! top bar directly into `softbuffer`'s `u32` buffer without per-frame heap allocations.

use std::time::{Duration, Instant};

use selkies_client_core::decode::StillOverlayCompositor;
use selkies_client_core::monitors::ViewportRect;

mod badges;

/// Top-edge hover trigger sliver height in logical pixels when the floating bar is hidden.
pub const TRIGGER_H: f32 = 10.0;

/// Expanded floating top chrome bar height in logical pixels.
pub const BAR_H: f32 = 34.0;

/// Borderless edge/corner resize hit-test margin in logical pixels when windowed & unmaximized.
pub const RESIZE_BORDER: f32 = 6.0;

/// Right-aligned chrome button width in logical pixels.
const BUTTON_W: f32 = 36.0;

/// Left-aligned `[Hub]` pill button X offset in logical pixels.
const HUB_BTN_X: f32 = 8.0;

/// Left-aligned `[Hub]` pill button Y offset in logical pixels.
const HUB_BTN_Y: f32 = 6.0;

/// Left-aligned `[Hub]` pill button width in logical pixels.
const HUB_BTN_W: f32 = 54.0;

/// Left-aligned `[Hub]` pill button height in logical pixels.
const HUB_BTN_H: f32 = 22.0;

/// Double-click interval on the title bar to toggle maximize/restore.
const DOUBLE_CLICK_WINDOW: Duration = Duration::from_millis(380);

/// How far the pointer goes with the bar held before the window goes with it, in logical pixels, and
/// how far apart two clicks are at most that are one double click.
const DRAG_AFTER: f32 = 4.0;

/// The color behind the picture, and where none is.
const BEHIND: u32 = 0x000B_0F19;
/// How many pixels of the interface are looked at together for whether any is to be seen.
const CLEAR: usize = 64;

/// Borrowed straight-alpha RGBA8 image slice passed to [`composite_frame`].
#[derive(Clone, Copy, Debug)]
pub struct RgbaImageRef<'a> {
    /// Tightly packed RGBA8 pixel bytes (`width * height * 4`).
    pub pixels: &'a [u8],
    /// Image width in pixels.
    pub width: u32,
    /// Image height in pixels.
    pub height: u32,
}

/// Interactive button located on the floating top chrome bar.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ChromeButton {
    /// Return from the active remote session to the native Session Hub without closing the stream.
    ReturnToHub,
    /// Toggle window fullscreen state.
    Fullscreen,
    /// Minimize the OS window.
    Minimize,
    /// Toggle maximize / restore on the OS window.
    Maximize,
    /// Close the OS window.
    Close,
    /// Turn off the camera while the session has it, which stays in sight without the bar.
    CameraOff,
    /// Turn off the microphone, in the same way.
    MicrophoneOff,
}

/// Borderless 8-way resize edge or corner direction.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ResizeEdge {
    /// Top edge.
    North,
    /// Bottom edge.
    South,
    /// Right edge.
    East,
    /// Left edge.
    West,
    /// Top-right corner.
    NorthEast,
    /// Top-left corner.
    NorthWest,
    /// Bottom-right corner.
    SouthEast,
    /// Bottom-left corner.
    SouthWest,
}

/// Result of hit-testing a pointer coordinate against the borderless chrome.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChromeHit {
    /// Pointer is not interacting with resize borders or the visible top bar.
    None,
    /// Pointer is on one of the 8 borderless window resize edges/corners.
    Resize(ResizeEdge),
    /// Pointer is over one of the right-aligned window control buttons.
    Button(ChromeButton),
    /// Pointer is over the draggable title bar body.
    DragTitleBar,
}

/// Action triggered by a left mouse click on the floating top chrome bar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChromeClickAction {
    /// No chrome action; event should continue to UI/stream routing.
    None,
    /// Begin OS window resize along `ResizeEdge`.
    StartResize(ResizeEdge),
    /// The bar is held: the window goes with the pointer once that moves ([`ChromeState::drags`]).
    Hold,
    /// Double-click on the title bar toggled maximize/restore.
    ToggleMaximize,
    /// User clicked one of the window control buttons.
    Button(ChromeButton),
}

/// Stateful controller for one borderless desktop window's hover-reveal top chrome bar.
#[derive(Clone, Debug)]
pub struct ChromeState {
    /// Session or window title displayed on the left side of the bar.
    pub title: String,
    /// Active grab/fullscreen release shortcut label (for example `"Ctrl+Alt+G"`).
    pub grab_shortcut_label: String,
    /// Whether the floating hover top bar is enabled (`false` in Hub mode where the Hub draws its
    /// own integrated client-side decorations, while 8-edge borderless window resize stays active).
    pub enabled: bool,
    /// Whether to display the left-side `[Hub]` pill button for 1-click return to the Session Hub.
    pub show_hub_button: bool,
    /// Whether the top bar is currently revealed.
    pub visible: bool,
    /// Whether the top bar should always remain visible while [`Self::enabled`] is `true`.
    pub pinned_visible: bool,
    /// Currently hovered control button, if any.
    pub hovered_button: Option<ChromeButton>,
    /// Whether the window is currently fullscreen.
    pub fullscreen: bool,
    /// Whether the window is currently maximized.
    pub maximized: bool,
    /// Whether keyboard/pointer grab is currently active.
    pub grabbed: bool,
    /// Whether the user is actively dragging the title bar.
    pub dragging: bool,
    /// Whether the session has the user's camera.
    pub camera: bool,
    /// Whether the session has the user's microphone.
    pub microphone: bool,
    /// Where the interface's handle is, in logical pixels.
    pub handle: Option<[f32; 4]>,
    /// Whether the window lies over the desktop in seamless mode, without a bar of its own.
    pub overlay: bool,
    last_title_click: Option<(Instant, f32, f32)>,
    /// Where the bar was pressed, while it is held and the window has not moved.
    held_at: Option<(f32, f32)>,
}

impl Default for ChromeState {
    fn default() -> Self {
        Self::new("Selkies", "Ctrl+Alt+G")
    }
}

impl ChromeState {
    /// Creates a new borderless chrome controller with `title` and `grab_shortcut_label`.
    #[must_use]
    pub fn new(title: impl Into<String>, grab_shortcut_label: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            grab_shortcut_label: grab_shortcut_label.into(),
            enabled: true,
            show_hub_button: false,
            visible: false,
            pinned_visible: true,
            hovered_button: None,
            fullscreen: false,
            maximized: false,
            grabbed: false,
            dragging: false,
            camera: false,
            microphone: false,
            handle: None,
            overlay: false,
            last_title_click: None,
            held_at: None,
        }
    }

    /// Configures the Hub-vs-Session floating chrome split.
    ///
    /// In Hub mode (`in_session == false`), the floating hover top bar is completely disabled
    /// (zero hover trigger, zero drawn bar) because the Hub renders its own integrated window
    /// header, while 8-edge borderless window resizing stays active. In Streaming mode
    /// (`in_session == true`), the slim `TRIGGER_H` top-edge hover reveal bar is enabled and
    /// auto-hides whenever the pointer moves away.
    pub fn set_in_session(&mut self, in_session: bool) {
        self.enabled = in_session;
        self.pinned_visible = false;
        if !in_session {
            self.visible = false;
            self.hovered_button = None;
            self.dragging = false;
        }
    }

    /// Returns `true` when the floating bar should be rendered this frame.
    #[must_use]
    pub const fn is_bar_shown(&self) -> bool {
        self.enabled && (self.visible || self.pinned_visible || self.dragging)
    }

    /// Updates hover visibility and hovered button state for logical pointer `(x, y)` inside a
    /// window of logical size `(win_w, win_h)`. Returns `true` if visual state changed.
    pub fn on_pointer_move(&mut self, x: f32, y: f32, win_w: f32, _win_h: f32) -> bool {
        let prev_visible = self.visible;
        let prev_hover = self.hovered_button;

        if !self.enabled || !x.is_finite() || !y.is_finite() || win_w <= 0.0 {
            self.visible = false;
            self.hovered_button = self.badge_at(x, y, win_w);
            return prev_visible != self.visible || prev_hover != self.hovered_button;
        }

        if self.dragging {
            self.visible = true;
        } else if self.visible || self.pinned_visible {
            self.visible = (0.0..=BAR_H).contains(&y);
        } else {
            self.visible = (0.0..=TRIGGER_H).contains(&y);
        }

        self.hovered_button = if self.is_bar_shown() && (0.0..=BAR_H).contains(&y) {
            self.button_at(x, win_w)
                .or_else(|| self.badge_at(x, y, win_w))
        } else {
            self.badge_at(x, y, win_w)
        };

        prev_visible != self.visible || prev_hover != self.hovered_button
    }

    /// Clears hover state when the pointer leaves the window. Returns `true` if visuals changed.
    pub fn on_pointer_leave(&mut self) -> bool {
        let changed = self.visible || self.hovered_button.is_some();
        if !self.dragging {
            self.visible = false;
        }
        self.hovered_button = None;
        changed
    }

    /// Hit-tests `(x, y)` in logical pixels against borderless 8-edge resize borders and the
    /// floating top chrome bar.
    #[must_use]
    pub fn hit_test(&self, x: f32, y: f32, win_w: f32, win_h: f32) -> ChromeHit {
        if !x.is_finite() || !y.is_finite() || win_w <= 0.0 || win_h <= 0.0 {
            return ChromeHit::None;
        }
        if !self.fullscreen
            && !self.maximized
            && !self.is_on_handle(x, y)
            && let Some(edge) = hit_test_resize_edge(x, y, win_w, win_h)
        {
            return ChromeHit::Resize(edge);
        }
        if self.is_bar_shown() && (0.0..=BAR_H).contains(&y) {
            let badge = || self.badge_at(x, y, win_w);
            if let Some(btn) = self.button_at(x, win_w).or_else(badge) {
                return ChromeHit::Button(btn);
            }
            return ChromeHit::DragTitleBar;
        }
        self.badge_at(x, y, win_w)
            .map_or(ChromeHit::None, ChromeHit::Button)
    }

    /// Whether the interface's handle is there, which lies at the window's edge.
    fn is_on_handle(&self, x: f32, y: f32) -> bool {
        self.handle.is_some_and(|[left, top, w, h]| {
            (left..left + w).contains(&x) && (top..top + h).contains(&y)
        })
    }

    fn button_at(&self, x: f32, win_w: f32) -> Option<ChromeButton> {
        if let Some(btn) = right_button_at(x, win_w) {
            return Some(btn);
        }
        let min_width_for_hub = HUB_BTN_X + HUB_BTN_W + BUTTON_W * 4.0 + 16.0;
        if self.show_hub_button
            && win_w >= min_width_for_hub
            && (HUB_BTN_X..=(HUB_BTN_X + HUB_BTN_W)).contains(&x)
        {
            return Some(ChromeButton::ReturnToHub);
        }
        None
    }

    /// Processes a left mouse button press at logical `(x, y)` and returns the resulting
    /// [`ChromeClickAction`].
    pub fn on_left_press(
        &mut self,
        x: f32,
        y: f32,
        win_w: f32,
        win_h: f32,
        now: Instant,
    ) -> ChromeClickAction {
        match self.hit_test(x, y, win_w, win_h) {
            ChromeHit::None => ChromeClickAction::None,
            ChromeHit::Resize(edge) => ChromeClickAction::StartResize(edge),
            ChromeHit::Button(btn) => {
                self.last_title_click = None;
                ChromeClickAction::Button(btn)
            }
            ChromeHit::DragTitleBar => {
                if let Some((prev, px, py)) = self.last_title_click.take()
                    && now.saturating_duration_since(prev) <= DOUBLE_CLICK_WINDOW
                    && (x - px).hypot(y - py) <= DRAG_AFTER
                {
                    self.on_left_release();
                    return if self.fullscreen {
                        ChromeClickAction::Button(ChromeButton::Fullscreen)
                    } else {
                        ChromeClickAction::ToggleMaximize
                    };
                }
                self.last_title_click = Some((now, x, y));
                self.held_at = Some((x, y));
                self.dragging = true;
                ChromeClickAction::Hold
            }
        }
    }

    /// Whether the system is to move the window now, as the pointer went to `(x, y)` with the bar
    /// held. From then on the button is the system's, which may not tell of its release.
    pub fn drags(&mut self, x: f32, y: f32) -> bool {
        let far = |(px, py): (f32, f32)| (x - px).hypot(y - py) >= DRAG_AFTER;
        if self.fullscreen || !self.held_at.is_some_and(far) {
            return false;
        }
        self.last_title_click = None;
        self.on_left_release();
        true
    }

    /// Whether the bar is at `(x, y)`, one of its buttons included.
    #[must_use]
    pub fn has(&self, x: f32, y: f32, win_w: f32, win_h: f32) -> bool {
        let hit = self.hit_test(x, y, win_w, win_h);
        matches!(hit, ChromeHit::Button(_) | ChromeHit::DragTitleBar)
    }

    /// Where the Maximize button takes a press, as left, top, right, and bottom in logical pixels, while
    /// the bar is shown and the window does not fill the screen.
    #[cfg(any(windows, test))]
    #[must_use]
    pub fn maximize_place(&self, win_w: f32, win_h: f32) -> Option<[f32; 4]> {
        let (left, right) = (win_w - BUTTON_W * 2.0, win_w - BUTTON_W);
        // The window's edge lies over the top of the bar.
        let edge = if self.maximized { 0.0 } else { RESIZE_BORDER };
        let hit = self.hit_test((left + right) / 2.0, BAR_H / 2.0, win_w, win_h);
        let shown = hit == ChromeHit::Button(ChromeButton::Maximize) && !self.fullscreen;
        shown.then_some([left, edge, right, BAR_H])
    }

    /// Lets go of the bar.
    pub fn on_left_release(&mut self) {
        self.dragging = false;
        self.held_at = None;
    }

    /// Renders the floating dark translucent top bar directly into `out_rgba` (`width * bar_h * 4`
    /// bytes) without reallocating once `out_rgba` has sufficient capacity.
    ///
    /// Without the bar the badges of the camera and the microphone are drawn alone, over nothing.
    ///
    /// Returns `(width, height)` in physical pixels of the rendered bar (`(0, 0)` when hidden).
    pub fn render_bar_rgba(
        &self,
        win_width_px: u32,
        scale_factor: f32,
        out_rgba: &mut Vec<u8>,
    ) -> (u32, u32) {
        let shown = self.is_bar_shown();
        if !(shown || self.has_badge()) || win_width_px == 0 {
            out_rgba.clear();
            return (0, 0);
        }
        let scale = if scale_factor.is_finite() && scale_factor > 0.0 {
            scale_factor.clamp(0.5, 4.0)
        } else {
            1.0
        };
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "BAR_H * scale is strictly positive and bounded by 136 pixels"
        )]
        let bar_h = (f64::from(BAR_H) * f64::from(scale)).round().max(1.0) as u32;
        let len = (win_width_px as usize)
            .saturating_mul(bar_h as usize)
            .saturating_mul(4);
        out_rgba.clear();
        out_rgba.resize(len, 0);
        if !shown {
            self.draw_badges(out_rgba, win_width_px, bar_h, scale);
            return (win_width_px, bar_h);
        }

        // Dark translucent slate gradient with subtle 1px bottom hairline.
        let w = win_width_px as usize;
        let h = bar_h as usize;
        for y in 0..h {
            let is_bottom_line = y + 1 == h;
            let pixel = if is_bottom_line {
                [148u8, 163, 184, 72]
            } else {
                let t = (y * 12) / h.max(1);
                let base = 15u8.saturating_add(u8::try_from(t).unwrap_or(0));
                [base, base.saturating_add(4), base.saturating_add(12), 218]
            };
            let row_off = y * w * 4;
            for x in 0..w {
                let off = row_off + x * 4;
                out_rgba[off..off + 4].copy_from_slice(&pixel);
            }
        }

        let glyph_scale = scale.round().clamp(1.0, 3.0) as u32;
        let cy = (bar_h / 2) as i32;
        let btn_strip_w = (BUTTON_W * 4.0 * scale).round() as i32;
        let mut left_pad = (12.0 * scale).round() as i32;

        // Optional left-side `[Hub]` pill button for 1-click return to the Session Hub.
        let hub_x = (HUB_BTN_X * scale).round() as i32;
        let hub_y = (HUB_BTN_Y * scale).round() as i32;
        let hub_w = (HUB_BTN_W * scale).round() as i32;
        let hub_h = (HUB_BTN_H * scale).round().max(12.0) as i32;
        if self.show_hub_button
            && hub_x + hub_w + btn_strip_w + (16.0 * scale).round() as i32 <= win_width_px as i32
        {
            let hub_hovered = self.hovered_button == Some(ChromeButton::ReturnToHub);
            let bg = if hub_hovered {
                [51u8, 65, 85, 232]
            } else {
                [30u8, 41, 59, 204]
            };
            let border = if hub_hovered {
                [56u8, 189, 248, 230]
            } else {
                [100u8, 116, 139, 175]
            };
            draw_rect(
                out_rgba,
                win_width_px,
                bar_h,
                hub_x,
                hub_y,
                hub_w,
                hub_h,
                bg,
            );
            draw_rect_outline(
                out_rgba,
                win_width_px,
                bar_h,
                hub_x,
                hub_y,
                hub_w,
                hub_h,
                border,
            );
            let label = "< HUB";
            let label_w = bitmap_text_width(label, glyph_scale);
            let label_x = hub_x + ((hub_w - label_w) / 2).max(2);
            let label_y = hub_y + (hub_h - (7 * glyph_scale as i32)) / 2;
            let _ = draw_bitmap_text(
                out_rgba,
                win_width_px,
                bar_h,
                label_x,
                label_y,
                glyph_scale,
                label,
                if hub_hovered {
                    [255, 255, 255, 255]
                } else {
                    [226, 232, 240, 255]
                },
                hub_x + hub_w - 2,
            );
            left_pad = hub_x + hub_w + (10.0 * scale).round() as i32;
        }

        // Left brand dot (cyan/emerald when grabbed, indigo-cyan otherwise).
        let dot_r = (4.0 * scale).round().max(3.0) as i32;
        let dot_color = if self.grabbed {
            [52u8, 211, 153, 255]
        } else {
            [56u8, 189, 248, 255]
        };
        draw_filled_circle(
            out_rgba,
            win_width_px,
            bar_h,
            left_pad + dot_r,
            cy,
            dot_r,
            dot_color,
        );

        // Session title text beside brand dot.
        let title_x = left_pad + dot_r * 2 + (10.0 * scale).round() as i32;
        let text_y = cy - (7 * glyph_scale as i32) / 2;
        let badges_w = (self.badges_width() * scale).round() as i32;
        let right_text_limit =
            (win_width_px as i32 - btn_strip_w - badges_w - (12.0 * scale).round() as i32)
                .max(title_x);
        let title_end_x = draw_bitmap_text(
            out_rgba,
            win_width_px,
            bar_h,
            title_x,
            text_y,
            glyph_scale,
            &self.title,
            [241, 245, 249, 255],
            right_text_limit,
        );

        // Subtle grab-hotkey badge when grabbed or fullscreen.
        if self.grabbed || self.fullscreen {
            let badge_text = format!("{} release", self.grab_shortcut_label);
            let badge_text_w = bitmap_text_width(&badge_text, glyph_scale);
            let pad_x = (8.0 * scale).round() as i32;
            let badge_w = badge_text_w + pad_x * 2;
            let badge_h = (20.0 * scale).round() as i32;
            let badge_x = title_end_x + (14.0 * scale).round() as i32;
            let badge_y = cy - badge_h / 2;
            if badge_x + badge_w + 4 < right_text_limit {
                draw_rect(
                    out_rgba,
                    win_width_px,
                    bar_h,
                    badge_x,
                    badge_y,
                    badge_w,
                    badge_h,
                    [30, 58, 138, 180],
                );
                draw_rect_outline(
                    out_rgba,
                    win_width_px,
                    bar_h,
                    badge_x,
                    badge_y,
                    badge_w,
                    badge_h,
                    [96, 165, 250, 210],
                );
                let _ = draw_bitmap_text(
                    out_rgba,
                    win_width_px,
                    bar_h,
                    badge_x + pad_x,
                    cy - (7 * glyph_scale as i32) / 2,
                    glyph_scale,
                    &badge_text,
                    [219, 234, 254, 255],
                    badge_x + badge_w - pad_x,
                );
            }
        }

        // Right-aligned window controls: Fullscreen, Minimize, Maximize/Restore, Close.
        let bw = (BUTTON_W * scale).round().max(16.0) as i32;
        let buttons = [
            (ChromeButton::Fullscreen, win_width_px as i32 - bw * 4),
            (ChromeButton::Minimize, win_width_px as i32 - bw * 3),
            (ChromeButton::Maximize, win_width_px as i32 - bw * 2),
            (ChromeButton::Close, win_width_px as i32 - bw),
        ];

        for (btn, bx) in buttons {
            let hovered = self.hovered_button == Some(btn);
            if hovered {
                let bg = if btn == ChromeButton::Close {
                    [220u8, 38, 38, 225]
                } else {
                    [148u8, 163, 184, 72]
                };
                draw_rect(out_rgba, win_width_px, bar_h, bx, 0, bw, bar_h as i32, bg);
            }
            let icon_col = if hovered && btn == ChromeButton::Close {
                [255, 255, 255, 255]
            } else {
                [226, 232, 240, 255]
            };
            let cx = bx + bw / 2;
            let s = (5.0 * scale).round().max(4.0) as i32;
            match btn {
                ChromeButton::ReturnToHub
                | ChromeButton::CameraOff
                | ChromeButton::MicrophoneOff => {}
                ChromeButton::Minimize => {
                    draw_rect(
                        out_rgba,
                        win_width_px,
                        bar_h,
                        cx - s,
                        cy + s / 2,
                        s * 2,
                        glyph_scale as i32,
                        icon_col,
                    );
                }
                ChromeButton::Maximize => {
                    draw_rect_outline(
                        out_rgba,
                        win_width_px,
                        bar_h,
                        cx - s,
                        cy - s,
                        s * 2,
                        s * 2,
                        icon_col,
                    );
                    if self.maximized {
                        draw_rect_outline(
                            out_rgba,
                            win_width_px,
                            bar_h,
                            cx - s + 2,
                            cy - s - 2,
                            s * 2,
                            s * 2,
                            icon_col,
                        );
                    }
                }
                ChromeButton::Fullscreen => {
                    let arm = (s / 2).max(2);
                    // Four corner brackets indicating fullscreen toggle.
                    draw_rect(
                        out_rgba,
                        win_width_px,
                        bar_h,
                        cx - s,
                        cy - s,
                        arm,
                        1,
                        icon_col,
                    );
                    draw_rect(
                        out_rgba,
                        win_width_px,
                        bar_h,
                        cx - s,
                        cy - s,
                        1,
                        arm,
                        icon_col,
                    );
                    draw_rect(
                        out_rgba,
                        win_width_px,
                        bar_h,
                        cx + s - arm,
                        cy - s,
                        arm,
                        1,
                        icon_col,
                    );
                    draw_rect(
                        out_rgba,
                        win_width_px,
                        bar_h,
                        cx + s,
                        cy - s,
                        1,
                        arm,
                        icon_col,
                    );
                    draw_rect(
                        out_rgba,
                        win_width_px,
                        bar_h,
                        cx - s,
                        cy + s,
                        arm,
                        1,
                        icon_col,
                    );
                    draw_rect(
                        out_rgba,
                        win_width_px,
                        bar_h,
                        cx - s,
                        cy + s - arm,
                        1,
                        arm,
                        icon_col,
                    );
                    draw_rect(
                        out_rgba,
                        win_width_px,
                        bar_h,
                        cx + s - arm,
                        cy + s,
                        arm,
                        1,
                        icon_col,
                    );
                    draw_rect(
                        out_rgba,
                        win_width_px,
                        bar_h,
                        cx + s,
                        cy + s - arm,
                        1,
                        arm + 1,
                        icon_col,
                    );
                }
                ChromeButton::Close => {
                    for d in -s..=s {
                        draw_rect(
                            out_rgba,
                            win_width_px,
                            bar_h,
                            cx + d,
                            cy + d,
                            glyph_scale as i32,
                            glyph_scale as i32,
                            icon_col,
                        );
                        draw_rect(
                            out_rgba,
                            win_width_px,
                            bar_h,
                            cx + d,
                            cy - d,
                            glyph_scale as i32,
                            glyph_scale as i32,
                            icon_col,
                        );
                    }
                }
            }
        }

        self.draw_badges(out_rgba, win_width_px, bar_h, scale);
        (win_width_px, bar_h)
    }
}

/// Tests whether `(x, y)` falls on any of the 8 borderless resize edges or corners.
#[must_use]
pub fn hit_test_resize_edge(x: f32, y: f32, win_w: f32, win_h: f32) -> Option<ResizeEdge> {
    if win_w <= RESIZE_BORDER * 2.0 || win_h <= RESIZE_BORDER * 2.0 {
        return None;
    }
    let left = (0.0..RESIZE_BORDER).contains(&x);
    let right = x <= win_w && x > win_w - RESIZE_BORDER;
    let top = (0.0..RESIZE_BORDER).contains(&y);
    let bottom = y <= win_h && y > win_h - RESIZE_BORDER;

    match (left, right, top, bottom) {
        (true, _, true, _) => Some(ResizeEdge::NorthWest),
        (_, true, true, _) => Some(ResizeEdge::NorthEast),
        (true, _, _, true) => Some(ResizeEdge::SouthWest),
        (_, true, _, true) => Some(ResizeEdge::SouthEast),
        (_, _, true, _) => Some(ResizeEdge::North),
        (_, _, _, true) => Some(ResizeEdge::South),
        (true, _, _, _) => Some(ResizeEdge::West),
        (_, true, _, _) => Some(ResizeEdge::East),
        _ => None,
    }
}

fn right_button_at(x: f32, win_w: f32) -> Option<ChromeButton> {
    let from_right = win_w - x;
    if from_right < 0.0 {
        return None;
    }
    if from_right < BUTTON_W {
        Some(ChromeButton::Close)
    } else if from_right < BUTTON_W * 2.0 {
        Some(ChromeButton::Maximize)
    } else if from_right < BUTTON_W * 3.0 {
        Some(ChromeButton::Minimize)
    } else if from_right < BUTTON_W * 4.0 {
        Some(ChromeButton::Fullscreen)
    } else {
        None
    }
}

/// Fast zero-allocation-per-frame compositor writing letterboxed remote desktop video, optional
/// lossless PNG still-screen overlay, alpha-blended `selkies-ui` overlay, and hover-reveal top
/// chrome directly into `softbuffer`'s `0x00RRGGBB` pixel buffer.
///
/// `still_scratch` is reused across frames whenever `still_overlay` has active pixels so steady
/// streaming performs zero heap allocations per frame while never mutating the caller's decoded
/// video frame.
#[expect(
    clippy::too_many_arguments,
    reason = "compositor binds four optional source layers, destination geometry, output buffer, and reusable still scratch"
)]
pub fn composite_frame(
    video_rgba: Option<RgbaImageRef<'_>>,
    still_overlay: Option<&StillOverlayCompositor>,
    ui_rgba: Option<RgbaImageRef<'_>>,
    chrome_rgba: Option<RgbaImageRef<'_>>,
    dst_w: u32,
    dst_h: u32,
    dst_xrgb_u32: &mut [u32],
    still_scratch: &mut Vec<u8>,
) {
    let dw = dst_w as usize;
    let dh = dst_h as usize;
    let total = dw.saturating_mul(dh);
    if total == 0 || dst_xrgb_u32.len() < total {
        return;
    }
    let dst = &mut dst_xrgb_u32[..total];

    // 1. Letterboxed remote video + optional lossless PNG still-screen overlay.
    if let Some(vid) = video_rgba
        && vid.width > 0
        && vid.height > 0
        && vid.pixels.len() >= (vid.width as usize) * (vid.height as usize) * 4
    {
        let active_pixels: &[u8] = if let Some(still) = still_overlay
            && still.has_active_overlay()
        {
            let expected = (vid.width as usize) * (vid.height as usize) * 4;
            still_scratch.clear();
            still_scratch.extend_from_slice(&vid.pixels[..expected]);
            let _ = still.composite_onto(still_scratch, vid.width, vid.height);
            still_scratch.as_slice()
        } else {
            vid.pixels
        };

        let vp = ViewportRect::fit_aspect(dst_w as f32, dst_h as f32, vid.width, vid.height);
        blit_video_letterboxed(active_pixels, vid.width, vid.height, vp, dst_w, dst_h, dst);
    } else {
        dst.fill(BEHIND);
    }

    // 2. Alpha-blended `selkies-ui` overlay (scaled to destination if logical != physical).
    if let Some(ui) = ui_rgba
        && ui.width > 0
        && ui.height > 0
        && ui.pixels.len() >= (ui.width as usize) * (ui.height as usize) * 4
    {
        blend_rgba_stretched(ui.pixels, ui.width, ui.height, dst_w, dst_h, dst);
    }

    // 3. Hover-reveal floating top chrome bar anchored at `(0, 0)`.
    if let Some(chrome) = chrome_rgba
        && chrome.width > 0
        && chrome.height > 0
        && chrome.pixels.len() >= (chrome.width as usize) * (chrome.height as usize) * 4
    {
        blend_rgba_top_left(
            chrome.pixels,
            chrome.width,
            chrome.height,
            dst_w,
            dst_h,
            dst,
        );
    }
}

fn blit_video_letterboxed(
    src_rgba: &[u8],
    src_w: u32,
    src_h: u32,
    vp: ViewportRect,
    dst_w: u32,
    dst_h: u32,
    dst: &mut [u32],
) {
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "clamped viewport bounds lie within 0..=dst_w and 0..=dst_h"
    )]
    let x0 = vp.origin_x.floor().clamp(0.0, dst_w as f32) as usize;
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "clamped viewport bounds lie within 0..=dst_w and 0..=dst_h"
    )]
    let y0 = vp.origin_y.floor().clamp(0.0, dst_h as f32) as usize;
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "clamped viewport bounds lie within 0..=dst_w and 0..=dst_h"
    )]
    let x1 = (vp.origin_x + vp.width).ceil().clamp(0.0, dst_w as f32) as usize;
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "clamped viewport bounds lie within 0..=dst_w and 0..=dst_h"
    )]
    let y1 = (vp.origin_y + vp.height).ceil().clamp(0.0, dst_h as f32) as usize;

    let out_w = x1.saturating_sub(x0);
    let out_h = y1.saturating_sub(y0);
    if out_w == 0 || out_h == 0 {
        dst.fill(BEHIND);
        return;
    }

    let sw = src_w as usize;
    let sh = src_h as usize;
    let dw = dst_w as usize;

    // Only what the picture leaves free: most often that is nothing.
    dst[..y0 * dw].fill(BEHIND);
    dst[y1 * dw..].fill(BEHIND);
    if out_w < dw {
        for row in dst[y0 * dw..y1 * dw].chunks_exact_mut(dw) {
            row[..x0].fill(BEHIND);
            row[x1..].fill(BEHIND);
        }
    }

    // Fast 1:1 path when video matches destination viewport exactly.
    if out_w == sw && out_h == sh {
        for row in 0..out_h {
            let src_row = &src_rgba[row * sw * 4..(row + 1) * sw * 4];
            let dst_row = &mut dst[(y0 + row) * dw + x0..(y0 + row) * dw + x1];
            for (px, dst_px) in src_row.as_chunks::<4>().0.iter().zip(dst_row.iter_mut()) {
                *dst_px = xrgb_of(*px);
            }
        }
        return;
    }

    // Fixed-point nearest-neighbor scaling with zero allocations.
    let step_x = ((sw as u64) << 16) / (out_w as u64);
    let step_y = ((sh as u64) << 16) / (out_h as u64);

    for row in 0..out_h {
        let sy = (((row as u64) * step_y) >> 16) as usize;
        let sy = sy.min(sh - 1);
        let src_row = &src_rgba[sy * sw * 4..(sy + 1) * sw * 4];
        let dst_row = &mut dst[(y0 + row) * dw + x0..(y0 + row) * dw + x1];
        let mut acc_x: u64 = 0;
        for dst_px in dst_row.iter_mut() {
            let sx = ((acc_x >> 16) as usize).min(sw - 1);
            let off = sx * 4;
            *dst_px = pack_xrgb(src_row[off], src_row[off + 1], src_row[off + 2]);
            acc_x += step_x;
        }
    }
}

fn blend_rgba_stretched(
    src_rgba: &[u8],
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
    dst: &mut [u32],
) {
    let sw = src_w as usize;
    let sh = src_h as usize;
    let dw = dst_w as usize;
    let dh = dst_h as usize;

    if sw == dw && sh == dh {
        // Nearly all of it is clear in a session, which is seen many pixels at a time.
        let (pixels, _) = src_rgba.as_chunks::<4>();
        for (pixels, under) in pixels.chunks(CLEAR).zip(dst.chunks_mut(CLEAR)) {
            let any = pixels
                .iter()
                .fold(0, |any, px| any | u32::from_le_bytes(*px));
            if any >> 24 == 0 {
                continue;
            }
            for (px, dst_px) in pixels.iter().zip(under) {
                match px[3] {
                    0 => {}
                    255 => *dst_px = pack_xrgb(px[0], px[1], px[2]),
                    a => *dst_px = blend_pixel_over_xrgb(px[0], px[1], px[2], a, *dst_px),
                }
            }
        }
        return;
    }

    let step_x = ((sw as u64) << 16) / (dw as u64).max(1);
    let step_y = ((sh as u64) << 16) / (dh as u64).max(1);
    for dy in 0..dh {
        let sy = ((((dy as u64) * step_y) >> 16) as usize).min(sh - 1);
        let src_row = &src_rgba[sy * sw * 4..(sy + 1) * sw * 4];
        let dst_row = &mut dst[dy * dw..(dy + 1) * dw];
        let mut acc_x: u64 = 0;
        for dst_px in dst_row.iter_mut() {
            let sx = ((acc_x >> 16) as usize).min(sw - 1);
            let off = sx * 4;
            let a = src_row[off + 3];
            if a == 255 {
                *dst_px = pack_xrgb(src_row[off], src_row[off + 1], src_row[off + 2]);
            } else if a > 0 {
                *dst_px = blend_pixel_over_xrgb(
                    src_row[off],
                    src_row[off + 1],
                    src_row[off + 2],
                    a,
                    *dst_px,
                );
            }
            acc_x += step_x;
        }
    }
}

fn blend_rgba_top_left(
    src_rgba: &[u8],
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
    dst: &mut [u32],
) {
    let copy_w = (src_w.min(dst_w)) as usize;
    let copy_h = (src_h.min(dst_h)) as usize;
    let sw = src_w as usize;
    let dw = dst_w as usize;

    for y in 0..copy_h {
        let src_row = &src_rgba[y * sw * 4..y * sw * 4 + copy_w * 4];
        let dst_row = &mut dst[y * dw..y * dw + copy_w];
        for (px, dst_px) in src_row.as_chunks::<4>().0.iter().zip(dst_row.iter_mut()) {
            let a = px[3];
            if a == 0 {
                continue;
            }
            if a == 255 {
                *dst_px = pack_xrgb(px[0], px[1], px[2]);
            } else {
                *dst_px = blend_pixel_over_xrgb(px[0], px[1], px[2], a, *dst_px);
            }
        }
    }
}

#[inline]
const fn pack_xrgb(r: u8, g: u8, b: u8) -> u32 {
    ((r as u32) << 16) | ((g as u32) << 8) | (b as u32)
}

/// [`pack_xrgb`] of a whole pixel, in steps that a processor takes for many at a time.
#[inline]
const fn xrgb_of(rgba: [u8; 4]) -> u32 {
    let pixel = u32::from_le_bytes(rgba);
    ((pixel & 0xFF) << 16) | (pixel & 0xFF00) | ((pixel >> 16) & 0xFF)
}

#[inline]
const fn blend_pixel_over_xrgb(sr: u8, sg: u8, sb: u8, sa: u8, dst: u32) -> u32 {
    let dr = (dst >> 16) & 0xFF;
    let dg = (dst >> 8) & 0xFF;
    let db = dst & 0xFF;
    let a = sa as u32;
    let inv = 255 - a;
    let r = (sr as u32 * a + dr * inv + 127) / 255;
    let g = (sg as u32 * a + dg * inv + 127) / 255;
    let b = (sb as u32 * a + db * inv + 127) / 255;
    (r << 16) | (g << 8) | b
}

// --- Lightweight RGBA8 drawing primitives for the floating top chrome bar ---

#[expect(
    clippy::too_many_arguments,
    reason = "2D pixel rect primitive requires buffer, canvas dimensions, rect coordinates, and RGBA color"
)]
fn draw_rect(buf: &mut [u8], bw: u32, bh: u32, x: i32, y: i32, w: i32, h: i32, rgba: [u8; 4]) {
    if w <= 0 || h <= 0 || rgba[3] == 0 {
        return;
    }
    let x0 = x.max(0) as u32;
    let y0 = y.max(0) as u32;
    let x1 = (x + w).clamp(0, bw as i32) as u32;
    let y1 = (y + h).clamp(0, bh as i32) as u32;
    for py in y0..y1 {
        for px in x0..x1 {
            blend_rgba_pixel(buf, bw, px, py, rgba);
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "2D outline rect primitive requires buffer, canvas dimensions, rect coordinates, and RGBA color"
)]
fn draw_rect_outline(
    buf: &mut [u8],
    bw: u32,
    bh: u32,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    rgba: [u8; 4],
) {
    draw_rect(buf, bw, bh, x, y, w, 1, rgba);
    draw_rect(buf, bw, bh, x, y + h - 1, w, 1, rgba);
    draw_rect(buf, bw, bh, x, y, 1, h, rgba);
    draw_rect(buf, bw, bh, x + w - 1, y, 1, h, rgba);
}

fn draw_filled_circle(buf: &mut [u8], bw: u32, bh: u32, cx: i32, cy: i32, r: i32, rgba: [u8; 4]) {
    let r2 = r * r;
    for dy in -r..=r {
        for dx in -r..=r {
            if dx * dx + dy * dy <= r2 {
                let px = cx + dx;
                let py = cy + dy;
                if px >= 0 && py >= 0 && (px as u32) < bw && (py as u32) < bh {
                    blend_rgba_pixel(buf, bw, px as u32, py as u32, rgba);
                }
            }
        }
    }
}

fn blend_rgba_pixel(buf: &mut [u8], bw: u32, x: u32, y: u32, src: [u8; 4]) {
    let off = ((y as usize) * (bw as usize) + (x as usize)) * 4;
    if off + 4 > buf.len() {
        return;
    }
    let sa = u32::from(src[3]);
    if sa == 255 {
        buf[off..off + 4].copy_from_slice(&src);
        return;
    }
    let inv = 255 - sa;
    let da = u32::from(buf[off + 3]);
    let r = (u32::from(src[0]) * sa + u32::from(buf[off]) * inv + 127) / 255;
    let g = (u32::from(src[1]) * sa + u32::from(buf[off + 1]) * inv + 127) / 255;
    let b = (u32::from(src[2]) * sa + u32::from(buf[off + 2]) * inv + 127) / 255;
    let a = sa + (da * inv + 127) / 255;
    buf[off] = r as u8;
    buf[off + 1] = g as u8;
    buf[off + 2] = b as u8;
    buf[off + 3] = a.min(255) as u8;
}

fn bitmap_text_width(text: &str, scale: u32) -> i32 {
    let count = text.chars().count() as i32;
    if count == 0 {
        0
    } else {
        (count * 6 - 1) * (scale as i32)
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "bitmap text rasterizer requires target buffer, dims, position, scale, text, color, and clip right edge"
)]
fn draw_bitmap_text(
    buf: &mut [u8],
    bw: u32,
    bh: u32,
    mut x: i32,
    y: i32,
    scale: u32,
    text: &str,
    rgba: [u8; 4],
    max_x: i32,
) -> i32 {
    let s = scale as i32;
    for ch in text.chars() {
        if x + 5 * s > max_x {
            break;
        }
        let rows = glyph_5x7(ch);
        for (ry, &bits) in rows.iter().enumerate() {
            for rx in 0..5 {
                if (bits & (1 << (4 - rx))) != 0 {
                    draw_rect(buf, bw, bh, x + rx * s, y + (ry as i32) * s, s, s, rgba);
                }
            }
        }
        x += 6 * s;
    }
    x
}

/// Compact 5x7 bitmap font covering printable ASCII for the lightweight window chrome bar.
const fn glyph_5x7(ch: char) -> [u8; 7] {
    match ch.to_ascii_uppercase() {
        'A' => [0x0E, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'B' => [0x1E, 0x11, 0x11, 0x1E, 0x11, 0x11, 0x1E],
        'C' => [0x0E, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0E],
        'D' => [0x1E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x1E],
        'E' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x1F],
        'F' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x10],
        'G' => [0x0E, 0x11, 0x10, 0x17, 0x11, 0x11, 0x0F],
        'H' => [0x11, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'I' => [0x0E, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E],
        'J' => [0x07, 0x02, 0x02, 0x02, 0x12, 0x12, 0x0C],
        'K' => [0x11, 0x12, 0x14, 0x18, 0x14, 0x12, 0x11],
        'L' => [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1F],
        'M' => [0x11, 0x1B, 0x15, 0x15, 0x11, 0x11, 0x11],
        'N' => [0x11, 0x19, 0x15, 0x13, 0x11, 0x11, 0x11],
        'O' => [0x0E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'P' => [0x1E, 0x11, 0x11, 0x1E, 0x10, 0x10, 0x10],
        'Q' => [0x0E, 0x11, 0x11, 0x11, 0x15, 0x12, 0x0D],
        'R' => [0x1E, 0x11, 0x11, 0x1E, 0x14, 0x12, 0x11],
        'S' => [0x0F, 0x10, 0x10, 0x0E, 0x01, 0x01, 0x1E],
        'T' => [0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        'U' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'V' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x0A, 0x04],
        'W' => [0x11, 0x11, 0x11, 0x15, 0x15, 0x1B, 0x11],
        'X' => [0x11, 0x11, 0x0A, 0x04, 0x0A, 0x11, 0x11],
        'Y' => [0x11, 0x11, 0x0A, 0x04, 0x04, 0x04, 0x04],
        'Z' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x10, 0x1F],
        '0' => [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
        '1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
        '2' => [0x0E, 0x11, 0x01, 0x06, 0x08, 0x10, 0x1F],
        '3' => [0x1E, 0x01, 0x01, 0x0E, 0x01, 0x01, 0x1E],
        '4' => [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
        '5' => [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
        '6' => [0x06, 0x08, 0x10, 0x1E, 0x11, 0x11, 0x0E],
        '7' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        '8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
        '9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x0C],
        '+' => [0x00, 0x04, 0x04, 0x1F, 0x04, 0x04, 0x00],
        '-' => [0x00, 0x00, 0x00, 0x1F, 0x00, 0x00, 0x00],
        ':' => [0x00, 0x04, 0x04, 0x00, 0x04, 0x04, 0x00],
        '.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x04, 0x04],
        '/' => [0x01, 0x01, 0x02, 0x04, 0x08, 0x10, 0x10],
        '(' => [0x02, 0x04, 0x08, 0x08, 0x08, 0x04, 0x02],
        ')' => [0x08, 0x04, 0x02, 0x02, 0x02, 0x04, 0x08],
        '<' => [0x02, 0x04, 0x08, 0x10, 0x08, 0x04, 0x02],
        ' ' => [0x00; 7],
        _ => [0x00, 0x00, 0x00, 0x0E, 0x00, 0x00, 0x00],
    }
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;
    use selkies_client_core::StillTileUpdate;

    use super::*;

    #[test]
    fn the_maximize_button_is_said_where_it_takes_a_press() {
        let (w, h) = (1280.0, 720.0);
        let mut chrome = ChromeState::new("t", "g");
        (chrome.visible, chrome.pinned_visible) = (false, false);
        assert_eq!(chrome.maximize_place(w, h), None);
        chrome.visible = true;
        for maximized in [false, true] {
            chrome.maximized = maximized;
            let [left, top, right, bottom] = chrome.maximize_place(w, h).expect("a shown bar");
            let button = ChromeHit::Button(ChromeButton::Maximize);
            for (x, y) in [(left + 0.5, top + 0.5), (right - 0.5, bottom - 0.5)] {
                assert_eq!(chrome.hit_test(x, y, w, h), button);
            }
            for x in [left - 1.0, right + 1.0] {
                assert_ne!(chrome.hit_test(x, bottom - 1.0, w, h), button);
            }
        }
        chrome.fullscreen = true;
        assert_eq!(chrome.maximize_place(w, h), None, "it snaps nowhere");
    }

    #[test]
    fn the_window_goes_with_the_pointer_and_not_with_a_click() {
        let mut chrome = ChromeState::new("t", "g");
        let now = Instant::now();
        let press = |chrome: &mut ChromeState, x: f32, ms: u64| {
            let at = now + Duration::from_millis(ms);
            chrome.on_left_press(x, 16.0, 1280.0, 800.0, at)
        };
        chrome.on_pointer_move(300.0, 8.0, 1280.0, 800.0);
        assert!(!chrome.drags(400.0, 16.0), "nothing holds the bar");
        assert_eq!(press(&mut chrome, 300.0, 0), ChromeClickAction::Hold);
        assert!(!chrome.drags(302.0, 17.0), "a hand is never quite still");
        assert!(chrome.drags(304.0, 16.0));
        // The system has the button now and says nothing of its release: the bar goes all the same.
        assert!(!chrome.drags(400.0, 16.0));
        chrome.pinned_visible = false;
        chrome.on_pointer_move(400.0, 200.0, 1280.0, 800.0);
        assert!(!chrome.is_bar_shown());

        // A press soon after a move, or somewhere else, is no double click.
        chrome.on_pointer_move(300.0, 8.0, 1280.0, 800.0);
        assert_eq!(press(&mut chrome, 304.0, 100), ChromeClickAction::Hold);
        chrome.on_left_release();
        assert_eq!(press(&mut chrome, 500.0, 200), ChromeClickAction::Hold);
        chrome.on_left_release();
        let twice = press(&mut chrome, 501.0, 300);
        assert_eq!(twice, ChromeClickAction::ToggleMaximize);

        // What fills the screen is not moved, and two clicks give it back.
        chrome.fullscreen = true;
        assert_eq!(press(&mut chrome, 300.0, 1000), ChromeClickAction::Hold);
        assert!(!chrome.drags(400.0, 30.0));
        chrome.on_left_release();
        let twice = press(&mut chrome, 300.0, 1100);
        assert_eq!(twice, ChromeClickAction::Button(ChromeButton::Fullscreen));
    }

    #[test]
    fn borderless_chrome_hover_reveal_resize_edges_and_double_click_maximize() {
        let mut chrome = ChromeState::new("Workstation", "Ctrl+Alt+G");
        chrome.pinned_visible = false;
        assert!(!chrome.is_bar_shown());

        // Pointer in middle of window keeps bar hidden.
        assert!(!chrome.on_pointer_move(400.0, 200.0, 1280.0, 800.0));
        assert!(!chrome.is_bar_shown());

        // Pointer inside top TRIGGER_H sliver reveals the 34 px bar.
        assert!(chrome.on_pointer_move(400.0, 5.0, 1280.0, 800.0));
        assert!(chrome.is_bar_shown());

        // Stays visible while moving down within BAR_H (34 px).
        chrome.on_pointer_move(400.0, 28.0, 1280.0, 800.0);
        assert!(chrome.is_bar_shown());

        // Moving below BAR_H hides it cleanly.
        assert!(chrome.on_pointer_move(400.0, 40.0, 1280.0, 800.0));
        assert!(!chrome.is_bar_shown());

        // Verify all 8 resize edges when windowed & unmaximized.
        assert_eq!(
            hit_test_resize_edge(2.0, 2.0, 1280.0, 800.0),
            Some(ResizeEdge::NorthWest)
        );
        assert_eq!(
            hit_test_resize_edge(1278.0, 2.0, 1280.0, 800.0),
            Some(ResizeEdge::NorthEast)
        );
        assert_eq!(
            hit_test_resize_edge(2.0, 798.0, 1280.0, 800.0),
            Some(ResizeEdge::SouthWest)
        );
        assert_eq!(
            hit_test_resize_edge(1278.0, 798.0, 1280.0, 800.0),
            Some(ResizeEdge::SouthEast)
        );
        assert_eq!(
            hit_test_resize_edge(500.0, 2.0, 1280.0, 800.0),
            Some(ResizeEdge::North)
        );
        assert_eq!(
            hit_test_resize_edge(500.0, 798.0, 1280.0, 800.0),
            Some(ResizeEdge::South)
        );
        assert_eq!(
            hit_test_resize_edge(2.0, 400.0, 1280.0, 800.0),
            Some(ResizeEdge::West)
        );
        assert_eq!(
            hit_test_resize_edge(1278.0, 400.0, 1280.0, 800.0),
            Some(ResizeEdge::East)
        );

        // Double-click on title bar triggers ToggleMaximize.
        chrome.on_pointer_move(300.0, 8.0, 1280.0, 800.0);
        let t0 = Instant::now();
        assert_eq!(
            chrome.on_left_press(300.0, 16.0, 1280.0, 800.0, t0),
            ChromeClickAction::Hold
        );
        chrome.on_left_release();
        assert_eq!(
            chrome.on_left_press(300.0, 16.0, 1280.0, 800.0, t0 + Duration::from_millis(120)),
            ChromeClickAction::ToggleMaximize
        );

        // Right-aligned buttons hit-test accurately.
        assert_eq!(
            chrome.hit_test(1270.0, 16.0, 1280.0, 800.0),
            ChromeHit::Button(ChromeButton::Close)
        );
        assert_eq!(
            chrome.hit_test(1230.0, 16.0, 1280.0, 800.0),
            ChromeHit::Button(ChromeButton::Maximize)
        );
        assert_eq!(
            chrome.hit_test(1195.0, 16.0, 1280.0, 800.0),
            ChromeHit::Button(ChromeButton::Minimize)
        );
        assert_eq!(
            chrome.hit_test(1160.0, 16.0, 1280.0, 800.0),
            ChromeHit::Button(ChromeButton::Fullscreen)
        );
    }

    #[test]
    fn composite_frame_merges_video_still_ui_and_chrome_into_xrgb() {
        // 8x4 blue video frame, 4x4 green PNG still tile at (0, 0), 8x8 translucent red UI,
        // and rendered top chrome bar into an 8x8 destination buffer.
        let video_px: Vec<u8> = [20u8, 40, 220, 255]
            .into_iter()
            .cycle()
            .take(8 * 4 * 4)
            .collect();

        let mut png_bytes = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut png_bytes, 4, 4);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            let mut writer = enc.write_header().expect("png header");
            let green: Vec<u8> = [10u8, 230, 30, 255]
                .into_iter()
                .cycle()
                .take(4 * 4 * 4)
                .collect();
            writer.write_image_data(&green).expect("png data");
        }
        let mut still = StillOverlayCompositor::new();
        still
            .apply(&StillTileUpdate::Tile {
                stamp: 1,
                frame_width: 8,
                frame_height: 4,
                rect: [0, 0, 4, 4],
                more: false,
                png: Bytes::from(png_bytes),
            })
            .expect("apply still tile");

        // Transparent UI except bottom-right pixel (7, 7) solid white.
        let mut ui_px = vec![0u8; 8 * 8 * 4];
        let ui_last = (7 * 8 + 7) * 4;
        ui_px[ui_last..ui_last + 4].copy_from_slice(&[255, 255, 255, 255]);

        let mut chrome = ChromeState::new("Demo", "Ctrl+Alt+G");
        chrome.grabbed = true;
        let mut chrome_buf = Vec::new();
        let (cw, ch) = chrome.render_bar_rgba(64, 1.0, &mut chrome_buf);
        assert_eq!(cw, 64);
        assert_eq!(ch, 34);

        let mut dst = vec![0u32; 8 * 8];
        let mut scratch = Vec::new();
        composite_frame(
            Some(RgbaImageRef {
                pixels: &video_px,
                width: 8,
                height: 4,
            }),
            Some(&still),
            Some(RgbaImageRef {
                pixels: &ui_px,
                width: 8,
                height: 8,
            }),
            None,
            8,
            8,
            &mut dst,
            &mut scratch,
        );

        // 8x4 video inside 8x8 window letterboxes to rows 2..6.
        // Row 0 is letterbox background (#0B0F19).
        assert_eq!(dst[0], 0x000B_0F19);
        // Row 2 col 1 is inside the green still tile (10, 230, 30).
        assert_eq!(dst[2 * 8 + 1], pack_xrgb(10, 230, 30));
        // Row 2 col 6 is live blue video (20, 40, 220).
        assert_eq!(dst[2 * 8 + 6], pack_xrgb(20, 40, 220));
        // Row 7 col 7 is opaque white UI pixel.
        assert_eq!(dst[7 * 8 + 7], 0x00FF_FFFF);
    }

    #[test]
    fn what_a_picture_leaves_free_has_the_color_behind_it() {
        let picture = vec![0xFF; 4 * 4 * 4];
        let image = RgbaImageRef {
            pixels: &picture,
            width: 4,
            height: 4,
        };
        let shown = |video, width: u32, height: u32| {
            // Whatever was there before.
            let mut dst = vec![0x00AB_CDEF; (width * height) as usize];
            let (none, mut scratch) = (None, Vec::new());
            composite_frame(
                video,
                None,
                none,
                none,
                width,
                height,
                &mut dst,
                &mut scratch,
            );
            dst
        };
        let is_free = |at: usize| at % 8 < 2 || at % 8 >= 6;
        for (at, pixel) in shown(Some(image), 8, 4).into_iter().enumerate() {
            let expected = if is_free(at) { BEHIND } else { 0x00FF_FFFF };
            assert_eq!(pixel, expected, "at {at}, beside it");
        }
        for (at, pixel) in shown(Some(image), 4, 8).into_iter().enumerate() {
            let expected = if is_free(at / 4) { BEHIND } else { 0x00FF_FFFF };
            assert_eq!(pixel, expected, "at {at}, over and under it");
        }
        assert!(shown(None, 8, 4).iter().all(|pixel| *pixel == BEHIND));
    }

    #[test]
    fn hub_mode_disables_floating_bar_while_preserving_8_edge_resize_and_in_session_hub_pill() {
        let mut chrome = ChromeState::new("Remote Desktop", "Ctrl+Alt+G");
        chrome.show_hub_button = true;
        chrome.set_in_session(false);

        // Hub mode: zero hover trigger, zero drawn bar, zero top-bar click capture.
        assert!(!chrome.enabled);
        assert!(!chrome.is_bar_shown());
        assert!(!chrome.on_pointer_move(400.0, 2.0, 1280.0, 800.0));
        assert!(!chrome.is_bar_shown());
        assert_eq!(chrome.hit_test(400.0, 14.0, 1280.0, 800.0), ChromeHit::None);
        assert_eq!(chrome.hit_test(24.0, 14.0, 1280.0, 800.0), ChromeHit::None);
        let mut bar = Vec::new();
        assert_eq!(chrome.render_bar_rgba(1280, 1.0, &mut bar), (0, 0));
        assert!(bar.is_empty());

        // 8-edge borderless window resize still works in Hub mode.
        assert_eq!(
            chrome.hit_test(2.0, 2.0, 1280.0, 800.0),
            ChromeHit::Resize(ResizeEdge::NorthWest)
        );
        assert_eq!(
            chrome.hit_test(1278.0, 798.0, 1280.0, 800.0),
            ChromeHit::Resize(ResizeEdge::SouthEast)
        );
        assert_eq!(
            chrome.hit_test(500.0, 2.0, 1280.0, 800.0),
            ChromeHit::Resize(ResizeEdge::North)
        );

        // In-session mode: top 10px hover reveals the bar with clickable `[Hub]` pill on the left.
        chrome.set_in_session(true);
        assert!(chrome.enabled);
        assert!(!chrome.is_bar_shown());
        assert!(chrome.on_pointer_move(24.0, 8.0, 1280.0, 800.0));
        assert!(chrome.is_bar_shown());
        assert_eq!(chrome.hovered_button, Some(ChromeButton::ReturnToHub));
        assert_eq!(
            chrome.hit_test(24.0, 16.0, 1280.0, 800.0),
            ChromeHit::Button(ChromeButton::ReturnToHub)
        );
        assert_eq!(
            chrome.on_left_press(24.0, 16.0, 1280.0, 800.0, Instant::now()),
            ChromeClickAction::Button(ChromeButton::ReturnToHub)
        );
        let (cw, ch) = chrome.render_bar_rgba(1280, 1.0, &mut bar);
        assert_eq!((cw, ch), (1280, 34));
        assert_eq!(bar.len(), 1280 * 34 * 4);
    }
}
