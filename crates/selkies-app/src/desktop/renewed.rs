/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! New windows for those whose graphics card draws them no more.
//!
//! A card is reset by a fault of any program's, its driver is renewed while the session runs, or it
//! is taken away. Its window would show the last picture for good. A new one is made in its place,
//! which the card draws if it is back, and the processor if not; the session goes on meanwhile. The
//! card is looked for again then, as its driver may take a while to be renewed. One that fails soon
//! again is given up.

use super::*;

/// How long a card has to draw before it is trusted with another window.
const TRUST: Duration = Duration::from_secs(60);
/// When a card that did not come back is looked for first. Each time after waits twice as long.
const BACK: Duration = Duration::from_secs(5);
/// How often it is looked for, over some twenty minutes.
const LOOKS: u32 = 8;

/// What became of the graphics card.
#[derive(Debug, Default)]
pub(super) struct Card {
    /// When windows were last made anew.
    renewed: Option<Instant>,
    pub(super) given_up: bool,
    /// When it is looked for again, and how often it was.
    looks: Option<(Instant, u32)>,
    #[cfg(target_os = "linux")]
    slept: Option<Duration>,
}

impl Card {
    /// Windows are made anew `now`, as the card was lost.
    fn lost(&mut self, now: Instant) {
        let before = self.renewed.replace(now);
        self.given_up |= before.is_some_and(|before| now.saturating_duration_since(before) < TRUST);
        self.looks = (!self.given_up).then_some((now + BACK, 0));
    }

    /// Whether the card is to be looked for `now`, where it draws nothing.
    fn is_looked_for(&mut self, now: Instant) -> bool {
        let Some((at, times)) = self.looks.filter(|(at, _)| now >= *at) else {
            return false;
        };
        let next = times + 1;
        self.looks = (next < LOOKS).then(|| (at.max(now) + BACK * 2u32.pow(next), next));
        true
    }

    /// Whether the device slept since this was asked last.
    #[cfg(target_os = "linux")]
    fn has_slept(&mut self) -> bool {
        use rustix::time::{ClockId, clock_gettime};
        let read = |clock| {
            let read = clock_gettime(clock);
            let nanos = u32::try_from(read.tv_nsec).unwrap_or(0);
            Duration::new(u64::try_from(read.tv_sec).unwrap_or(0), nanos)
        };
        // One of the two stands still in sleep.
        let awake = read(ClockId::Monotonic);
        let slept = read(ClockId::Boottime).saturating_sub(awake);
        let before = self.slept.replace(slept);
        before.is_some_and(|before| slept.saturating_sub(before) > Duration::from_secs(1))
    }
}

impl DesktopApp {
    /// Makes a new window for each whose frames have failed for too long, whose card may have
    /// forgotten its pictures, or whose card is back.
    pub(super) fn renew_lost(&mut self, event_loop: &ActiveEventLoop, now: Instant) {
        #[cfg(target_os = "linux")]
        if self.card.has_slept() {
            self.renew_all(event_loop, |renderer| renderer.forgets);
            return;
        }
        if self.is_card_back(event_loop, now) {
            log::info!(target: "desktop", "the graphics card is back");
            (self.card.looks, self.card.renewed) = (None, Some(now));
            self.renew_all(event_loop, |renderer| !renderer.is_gpu);
            return;
        }
        let is_lost = |renderer: &Renderer| renderer.is_gpu && renderer.canvas.fails(now);
        if self.renderers().any(is_lost) {
            self.card.lost(now);
            log::warn!(target: "desktop", "the graphics card is lost; the windows are made anew");
            self.renew_all(event_loop, is_lost);
        }
    }

    fn renderers(&self) -> impl Iterator<Item = &Renderer> {
        let primary = self.primary.iter().map(|p| &p.renderer);
        primary.chain(self.secondaries.values().map(|sec| &sec.renderer))
    }

    /// Whether a card that was lost and draws none of the windows since can draw one again. A phone
    /// has no second window to try it with.
    fn is_card_back(&mut self, event_loop: &ActiveEventLoop, now: Instant) -> bool {
        let is_phone = cfg!(any(target_os = "android", target_os = "ios"));
        if is_phone || !self.card.is_looked_for(now) || self.renderers().all(|one| one.is_gpu) {
            return false;
        }
        let unseen = window_identity(Window::default_attributes()).with_visible(false);
        Presenter::new(event_loop, unseen).is_ok()
    }

    /// Makes the windows anew whose renderer `is_lost`.
    fn renew_all(&mut self, event_loop: &ActiveEventLoop, is_lost: impl Fn(&Renderer) -> bool) {
        let others = self.secondaries.iter();
        let others = others.filter(|(_, sec)| is_lost(&sec.renderer));
        let others: Vec<WindowId> = others.map(|(id, _)| *id).collect();
        if self.primary.as_ref().is_some_and(|p| is_lost(&p.renderer)) {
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
            Self::create_window_and_renderer(event_loop, attrs, &old.painter, !self.card.given_up)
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
            composing: String::new(),
            click_through: ClickThrough::new(),
            bar_strut,
            last_active_split: None,
            last_bar_strip: None,
            ..old
        };
        self.secondaries.insert(sec.window.id(), sec);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_card_that_fails_soon_again_is_given_up() {
        let (mut card, now) = (Card::default(), Instant::now());
        card.lost(now);
        assert!(!card.given_up, "it may be back");
        card.lost(now + TRUST * 2);
        assert!(!card.given_up, "that was another time");
        card.lost(now + TRUST * 5 / 2);
        assert!(card.given_up);
        assert!(!card.is_looked_for(now + TRUST * 10), "for good");
    }

    #[test]
    fn a_card_that_is_away_is_looked_for_less_and_less_and_not_for_ever() {
        let (mut card, begun) = (Card::default(), Instant::now());
        assert!(!card.is_looked_for(begun), "none was lost");
        card.lost(begun);
        let looks = (0..7_200u64).filter(|s| card.is_looked_for(begun + Duration::from_secs(*s)));
        assert_eq!(
            looks.collect::<Vec<_>>(),
            [5, 15, 35, 75, 155, 315, 635, 1_275]
        );
    }
}
