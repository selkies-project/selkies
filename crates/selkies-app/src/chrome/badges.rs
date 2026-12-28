/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The user's camera and microphone in the window's chrome, for as long as the session has them.
//!
//! A badge beside the window's buttons says of each that it is on, and turns it off when pressed. It is
//! there with the bar and without it, and drawn over all else, since a program outside a browser has
//! nobody else to show its user that somebody sees or hears them.

use super::*;

/// The size of a badge and what is beside it, in logical pixels.
const WIDTH: f32 = 92.0;
const HEIGHT: f32 = 22.0;
const GAP: f32 = 6.0;

impl ChromeState {
    /// The badges there are to show, with the bar or without, from the window's buttons on. The hub
    /// closes the camera, but the session behind it goes on hearing the microphone.
    fn badges(&self) -> impl Iterator<Item = ChromeButton> {
        let shown = self.enabled || self.overlay;
        let camera = (shown && self.camera).then_some(ChromeButton::CameraOff);
        let microphone = self.microphone.then_some(ChromeButton::MicrophoneOff);
        camera.into_iter().chain(microphone)
    }

    /// Whether there is a badge to show.
    pub(super) fn has_badge(&self) -> bool {
        self.badges().next().is_some()
    }

    /// Where the badges are in a window `win_w` wide, each as its left and top edge, its width, and
    /// its height in logical pixels. In seamless mode the window takes no clicks but where it is told
    /// to, which these are part of.
    pub fn badge_rects(&self, win_w: f32) -> impl Iterator<Item = [f32; 4]> {
        let top = (BAR_H - HEIGHT) / 2.0;
        self.placed(win_w)
            .map(move |(_, x)| [x, top, WIDTH, HEIGHT])
    }

    /// The width the badges take, in logical pixels.
    pub(super) fn badges_width(&self) -> f32 {
        self.badges().map(|_| WIDTH + GAP).sum()
    }

    /// The badges with their left edges in a window `win_w` wide, in logical pixels. In a window too
    /// narrow for them they go over the title and the buttons, and never out of it.
    fn placed(&self, win_w: f32) -> impl Iterator<Item = (ChromeButton, f32)> {
        let all = self.badges_width();
        let end = (win_w - BUTTON_W * 4.0).max(all.min(win_w));
        let left = move |at: usize| end - (WIDTH + GAP) * (at + 1) as f32;
        let badges = self.badges().enumerate();
        badges.map(move |(at, badge)| (badge, left(at).max(0.0)))
    }

    /// The badge at a point of the window, in logical pixels.
    pub(super) fn badge_at(&self, x: f32, y: f32, win_w: f32) -> Option<ChromeButton> {
        let top = (BAR_H - HEIGHT) / 2.0;
        let mut placed = self.placed(win_w);
        let hit = placed.find(|(_, left)| (*left..=left + WIDTH).contains(&x));
        hit.filter(|_| (top..=top + HEIGHT).contains(&y))
            .map(|(badge, _)| badge)
    }

    /// Draws the badges into the bar's pixels.
    pub(super) fn draw_badges(&self, out: &mut [u8], width: u32, bar_h: u32, scale: f32) {
        let px = |logical: f32| (logical * scale).round() as i32;
        let glyph = scale.round().clamp(1.0, 3.0) as u32;
        let (w, h) = (px(WIDTH), px(HEIGHT));
        let (y, middle) = ((bar_h as i32 - h) / 2, bar_h as i32 / 2);
        for (badge, left) in self.placed(width as f32 / scale) {
            let (label, back) = if self.hovered_button == Some(badge) {
                ("TURN OFF", [220, 38, 38, 255])
            } else if badge == ChromeButton::CameraOff {
                ("CAMERA ON", [127, 29, 29, 235])
            } else {
                ("MIC ON", [127, 29, 29, 235])
            };
            let x = px(left);
            draw_rect(out, width, bar_h, x, y, w, h, back);
            let edge = [248, 113, 113, 230];
            draw_rect_outline(out, width, bar_h, x, y, w, h, edge);
            let white = [255, 255, 255, 255];
            draw_filled_circle(out, width, bar_h, x + px(12.0), middle, px(4.0), white);
            let text = (x + px(24.0), middle - 7 * glyph as i32 / 2);
            let end = x + w - px(4.0);
            let _ = draw_bitmap_text(out, width, bar_h, text.0, text.1, glyph, label, white, end);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const W: f32 = 1280.0;

    fn chrome(camera: bool) -> ChromeState {
        let mut chrome = ChromeState::default();
        chrome.set_in_session(true);
        chrome.camera = camera;
        chrome
    }

    /// The pixels of the drawn chrome that are not clear, by their columns.
    fn drawn(chrome: &ChromeState, scale: f32) -> Vec<f32> {
        let mut out = Vec::new();
        let (w, h) = chrome.render_bar_rgba((W * scale) as u32, scale, &mut out);
        assert_eq!(out.len(), (w * h * 4) as usize);
        let pixels = out.as_chunks::<4>().0.iter().enumerate();
        let seen = pixels.filter(|(_, pixel)| pixel[3] > 0);
        seen.map(|(at, _)| (at as u32 % w) as f32 / scale).collect()
    }

    #[test]
    fn the_camera_is_shown_without_the_bar_and_turned_off_there() {
        let mut chrome = chrome(true);
        assert!(!chrome.is_bar_shown(), "the pointer is elsewhere");
        for scale in [1.0, 1.5, 2.0] {
            let seen = drawn(&chrome, scale);
            assert!(!seen.is_empty(), "at {scale}");
            // All that is drawn is where a press turns it off.
            for x in seen {
                let hit = chrome.hit_test(x + 0.5, BAR_H / 2.0, W, 720.0);
                let off = ChromeHit::Button(ChromeButton::CameraOff);
                assert_eq!(hit, off, "at {scale}, {x}");
            }
        }
        let x = W - BUTTON_W * 4.0 - WIDTH / 2.0;
        assert_eq!(
            chrome.on_left_press(x, BAR_H / 2.0, W, 720.0, Instant::now()),
            ChromeClickAction::Button(ChromeButton::CameraOff)
        );
        // The rest of the picture's top is the session's.
        let beside = chrome.hit_test(x - WIDTH, BAR_H / 2.0, W, 720.0);
        assert_eq!(beside, ChromeHit::None);

        chrome.on_pointer_move(x, 2.0, W, 720.0);
        assert!(chrome.is_bar_shown());
        let hit = chrome.hit_test(x, BAR_H / 2.0, W, 720.0);
        assert_eq!(hit, ChromeHit::Button(ChromeButton::CameraOff));
    }

    #[test]
    fn in_seamless_mode_the_badge_is_all_there_is_of_the_bar() {
        let mut chrome = chrome(true);
        chrome.set_in_session(false);
        chrome.overlay = true;
        let [x, y, w, h] = chrome.badge_rects(W).next().expect("a badge");
        let seen = drawn(&chrome, 1.0);
        assert!(!seen.is_empty() && seen.iter().all(|at| (x..x + w).contains(at)));
        let (x, y) = (x + w / 2.0, y + h / 2.0);
        assert!(chrome.on_pointer_move(x, y, W, 720.0));
        assert_eq!(chrome.hovered_button, Some(ChromeButton::CameraOff));
        assert!(!chrome.is_bar_shown());
        assert_eq!(
            chrome.on_left_press(x, y, W, 720.0, Instant::now()),
            ChromeClickAction::Button(ChromeButton::CameraOff)
        );
        chrome.on_pointer_move(x, 1.0, W, 720.0);
        assert!(!chrome.is_bar_shown(), "the bar stays away");
        chrome.camera = false;
        assert_eq!(chrome.badge_rects(W).next(), None);
        assert_eq!(drawn(&chrome, 1.0), [0.0; 0]);
    }

    #[test]
    fn a_window_narrower_than_the_badge_and_the_buttons_has_it_all_the_same() {
        let narrow = chrome(true).badge_at(WIDTH / 2.0, BAR_H / 2.0, 200.0);
        assert_eq!(narrow, Some(ChromeButton::CameraOff));
    }

    #[test]
    fn the_microphone_has_a_badge_of_its_own_beside_the_cameras() {
        for (camera, width) in [(false, W), (true, W), (true, 390.0), (true, 200.0)] {
            let mut chrome = chrome(camera);
            chrome.microphone = true;
            // In a session, over the desktop in seamless mode, and in the hub.
            for (session, overlay) in [(true, false), (false, true), (false, false)] {
                chrome.set_in_session(session);
                chrome.overlay = overlay;
                let camera = camera && (session || overlay);
                let rects: Vec<_> = chrome.badge_rects(width).collect();
                assert_eq!(rects.len(), 1 + usize::from(camera));
                let [x, y, w, h] = rects[rects.len() - 1];
                assert!(x >= 0.0 && x + w <= width, "{x} in {width}");
                assert!(rects.len() == 1 || x + w <= rects[0][0], "apart in {width}");
                assert_eq!(
                    chrome.on_left_press(x + w / 2.0, y + h / 2.0, width, 720.0, Instant::now()),
                    ChromeClickAction::Button(ChromeButton::MicrophoneOff)
                );
            }
        }
    }

    #[test]
    fn the_windows_edge_leaves_the_handle_its_presses() {
        let mut chrome = chrome(false);
        let edge = ChromeHit::Resize(ResizeEdge::West);
        assert_eq!(chrome.hit_test(2.0, 300.0, W, 720.0), edge);
        chrome.handle = Some([0.0, 280.0, 8.0, 56.0]);
        assert_eq!(chrome.hit_test(2.0, 300.0, W, 720.0), ChromeHit::None);
        assert_eq!(chrome.hit_test(2.0, 279.0, W, 720.0), edge);
        let press = chrome.on_left_press(2.0, 300.0, W, 720.0, Instant::now());
        assert_eq!(press, ChromeClickAction::None);
    }

    #[test]
    fn nothing_is_shown_where_the_session_has_no_camera() {
        assert_eq!(drawn(&chrome(false), 1.0), [0.0; 0]);
        let mut hub = chrome(true);
        hub.set_in_session(false);
        assert_eq!(drawn(&hub, 1.0), [0.0; 0], "the hub closes it");
    }
}
