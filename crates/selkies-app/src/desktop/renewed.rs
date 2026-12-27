/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! New windows for those whose graphics card draws them no more.
//!
//! A card is reset by a fault of any program's, its driver is renewed while the session runs, or it
//! is taken away. Its window would show the last picture for good. A new one is made in its place,
//! which the card draws if it is back, and the processor if not; the session goes on meanwhile. A
//! card that fails soon again is given up.

use super::*;

/// How long a card has to draw before it is trusted with another window.
const TRUST: Duration = Duration::from_secs(60);

impl DesktopApp {
    /// Makes a new window for each whose frames have failed for too long.
    pub(super) fn renew_lost(&mut self, event_loop: &ActiveEventLoop, now: Instant) {
        let is_lost = |renderer: &Renderer| renderer.is_gpu && renderer.canvas.fails(now);
        let primary = self.primary.as_ref().is_some_and(|p| is_lost(&p.renderer));
        let others = self.secondaries.iter();
        let others = others.filter(|(_, sec)| is_lost(&sec.renderer));
        let others: Vec<WindowId> = others.map(|(id, _)| *id).collect();
        if !primary && others.is_empty() {
            return;
        }
        let before = self.renewed.replace(now);
        self.no_card |= gives_up(before, now);
        log::warn!(target: "desktop", "the graphics card is lost; the windows are made anew");
        if primary {
            self.renew_primary(event_loop);
        }
        for id in others {
            self.renew_display(event_loop, id);
        }
    }

    fn renew_primary(&mut self, event_loop: &ActiveEventLoop) {
        self.keep_place();
        if let Some(id) = self.primary.as_ref().map(|p| p.window.id()) {
            self.leave(id);
        }
        self.voice = None;
        self.leave_primary();
        // The mode begins anew over the new window, where that can be seen through.
        self.leave_overlay();
        self.resumed(event_loop);
    }

    /// Makes the window of a further display anew, where the old one is.
    fn renew_display(&mut self, event_loop: &ActiveEventLoop, id: WindowId) {
        self.leave(id);
        let Some(old) = self.secondaries.remove(&id) else {
            return;
        };
        let attrs = window_identity(Window::default_attributes())
            .with_title(format!("Selkies - {}", old.id))
            .with_decorations(false)
            .with_transparent(true)
            .with_resizable(true)
            .with_min_inner_size(LogicalSize::<f64>::from(place::LEAST))
            .with_inner_size(old.window.inner_size())
            .with_maximized(old.window.is_maximized())
            .with_fullscreen(old.window.fullscreen());
        let attrs = match old.window.outer_position() {
            Ok(at) => attrs.with_position(at),
            Err(_) => attrs,
        };
        let Some((window, renderer)) =
            Self::create_window_and_renderer(event_loop, attrs, &old.painter, !self.no_card)
        else {
            log::warn!(target: "desktop", "nothing draws the window of {}", old.id);
            self.front.topology.detach(&old.id);
            self.front.forget_keys(&old.id);
            return;
        };
        window.set_ime_allowed(!cfg!(any(target_os = "android", target_os = "ios")));
        #[cfg_attr(
            not(windows),
            expect(unused_mut, reason = "Windows lays the window with it")
        )]
        let mut bar_strut = BarStrut::new();
        if self.seamless_overlay {
            surface::see_through(&window, true);
            #[cfg(target_os = "macos")]
            crate::clickthrough::fit_macos_visible_frame(&window);
            #[cfg(windows)]
            bar_strut.cover(&window);
        }
        window.request_redraw();
        let sec = SecondaryWindow {
            window,
            renderer,
            crosses: None,
            mouse_buttons: 0,
            modifiers: ModifiersState::empty(),
            cursor_grabbed: false,
            applied_cursor: None,
            covered: false,
            seen: Seen::default(),
            writing_at: None,
            unfinished: None,
            click_through: ClickThrough::new(),
            bar_strut,
            last_active_split: None,
            last_bar_strip: None,
            ..old
        };
        self.secondaries.insert(sec.window.id(), sec);
    }
}

/// Whether a card that failed `before` too is given up `now`.
fn gives_up(before: Option<Instant>, now: Instant) -> bool {
    before.is_some_and(|before| now.saturating_duration_since(before) < TRUST)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_card_that_fails_soon_again_is_given_up() {
        let now = Instant::now();
        assert!(!gives_up(None, now), "it may be back");
        assert!(gives_up(Some(now), now + TRUST / 2));
        assert!(
            !gives_up(Some(now), now + TRUST * 2),
            "that was another time"
        );
    }
}
