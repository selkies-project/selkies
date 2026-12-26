/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Gaming mode, and the pointer locked to the stream: the session is told how far the mouse went, and
//! not where the pointer is, so that a view goes on turning past the edge of the window.
//!
//! The mode is the whole screen, the whole keyboard, and the locked pointer in one. The interface's
//! button and Ctrl+Shift+X begin it; the same chord, three quick presses of Escape, and the grab's own
//! chord end it. Ctrl+Shift+click locks the pointer alone, and Escape gives it back.
//!
//! The mouse's own motion comes as a device's event. Where the system cannot hold the pointer still
//! (X11) it is kept in the window, out of sight, and its places are not told.

use selkies_client_core::monitors::ViewportRect;
use selkies_ui::contract::SessionRole;
use selkies_ui::state::ToastLevel;

use super::*;

/// How soon one press of Escape has to follow the other to count with it.
const QUICK: Duration = Duration::from_secs(1);

/// What the mode knows.
#[derive(Debug, Default)]
pub(super) struct Gaming {
    on: bool,
    /// Whether the pointer is locked to the stream.
    pub(super) locked: bool,
    /// Whether another window has the focus, on whose end the mode is taken up again.
    away: bool,
    way: Way,
    /// What says how far the mouse went, where the window's own events do not say it right.
    #[cfg(target_os = "linux")]
    motion: Option<crate::motion_x11::Motion>,
    escapes: Escapes,
}

/// How far the mouse went that the session does not know of yet.
#[derive(Debug, Default)]
struct Way(f64, f64);

impl Way {
    fn add(&mut self, by: (f64, f64), scale: (f64, f64)) {
        let (x, y) = (by.0 * scale.0, by.1 * scale.1);
        if x.is_finite() && y.is_finite() {
            *self = Self(self.0 + x, self.1 + y);
        }
    }

    /// The whole pixels of it; what is left of one stays.
    fn take(&mut self) -> Option<(i32, i32)> {
        let whole = (self.0.trunc(), self.1.trunc());
        *self = Self(self.0 - whole.0, self.1 - whole.1);
        let (x, y) = (whole.0 as i32, whole.1 as i32);
        ((x, y) != (0, 0)).then_some((x, y))
    }
}

/// The presses of Escape that follow each other.
#[derive(Debug, Default)]
struct Escapes(Option<(Instant, u8)>);

impl Escapes {
    /// Whether this press is the third in a row.
    fn third(&mut self, escape: bool, now: Instant) -> bool {
        let before = self.0.take().map_or(0, |(at, many)| {
            if now.duration_since(at) <= QUICK {
                many
            } else {
                0
            }
        });
        if !escape || before == 2 {
            return escape;
        }
        self.0 = Some((now, before + 1));
        false
    }
}

impl DesktopApp {
    /// Begin or end the mode.
    pub(super) fn set_gaming(&mut self, on: bool) {
        if on == self.gaming.on || (on && !self.may_lock()) {
            return;
        }
        self.gaming.on = on;
        self.gaming.away = false;
        self.gaming.escapes = Escapes::default();
        self.fill_screen(on);
        self.hold_all(on);
        if on {
            let state = &mut self.front.ui.state;
            let words = state.translator().t("sections.shortcuts.gamingMode");
            let leave = format!("{words}: Ctrl + Shift + X");
            state.push_toast(ToastLevel::Info, leave, 5_000);
        }
        self.front.ui.mark_dirty();
    }

    /// Have the window fill the screen, or stand on it again.
    fn fill_screen(&mut self, whole: bool) {
        // The keys of the chord are down in the session, which the change forgets.
        self.keys.clear();
        self.front.send_control(encoder::key_release_all());
        let mode = if whole {
            DisplayMode::Fullscreen
        } else {
            DisplayMode::Windowed
        };
        if let Some(command) = self.front.ui.state.set_display_mode(mode) {
            self.front.execute_ui_command(command);
        }
        self.front.ui.mark_dirty();
    }

    /// Take or give back the whole keyboard and the pointer.
    fn hold_all(&mut self, on: bool) {
        self.front.grab.set_grabbed(on);
        let streams = self.front.mode == FrontMode::Streaming && !self.interface_open();
        let owner = &mut self.front.ui.state.snapshot.input_ownership;
        if on {
            *owner = InputOwnership::GamingLock;
        } else if streams {
            *owner = InputOwnership::Streaming;
        }
        if let Some(p) = self.primary.as_mut() {
            p.chrome.grabbed = on;
            p.window.request_redraw();
        }
        self.lock_pointer(on);
    }

    fn interface_open(&self) -> bool {
        let state = &self.front.ui.state;
        state.dashboard_open || state.modal != ModalKind::None
    }

    /// Whether the pointer can be the session's alone.
    fn may_lock(&self) -> bool {
        self.front.mode == FrontMode::Streaming
            && !self.interface_open()
            && self.front.ui.state.snapshot.role != SessionRole::Viewer
    }

    fn lock_pointer(&mut self, lock: bool) {
        let Some(p) = self.primary.as_mut() else {
            return;
        };
        if lock {
            let window = &p.window;
            let held = window
                .set_cursor_grab(CursorGrabMode::Locked)
                .or_else(|_| window.set_cursor_grab(CursorGrabMode::Confined));
            if let Err(error) = held {
                log::warn!(target: "desktop", "the pointer cannot be locked: {error}");
                return;
            }
            window.set_cursor_visible(false);
            p.applied_cursor = Some(AppliedCursor::Hidden);
            p.cursor_grabbed = true;
            self.gaming.locked = true;
            self.gaming.way = Way::default();
            #[cfg(target_os = "linux")]
            {
                self.gaming.motion = crate::motion_x11::Motion::of(&p.window);
            }
        } else if std::mem::take(&mut self.gaming.locked) {
            apply_cursor_grab(&p.window, false, &mut p.cursor_grabbed);
            apply_cursor_grab(
                &p.window,
                self.front.grab.is_grabbed(),
                &mut p.cursor_grabbed,
            );
            p.applied_cursor = None;
            #[cfg(target_os = "linux")]
            {
                self.gaming.motion = None;
            }
            self.sync_primary_cursor();
        }
    }

    /// Take `event` of the primary window where the mode has a say in it; whether it was the mode's.
    pub(super) fn take_by_game(&mut self, id: WindowId, event: &WindowEvent) -> bool {
        let Some(p) = self.primary.as_ref().filter(|p| p.window.id() == id) else {
            return false;
        };
        let locked = self.gaming.locked;
        match event {
            WindowEvent::CursorMoved { .. } => locked,
            WindowEvent::MouseInput { state, button, .. } => {
                let pressed = *state == ElementState::Pressed;
                if locked {
                    let button = winit_button_to_wire_bit(*button);
                    let held = p.mouse_buttons;
                    self.press_locked(if pressed {
                        held | button
                    } else {
                        held & !button
                    });
                    return true;
                }
                let first = pressed && *button == WinitMouseButton::Left;
                let mods = p.modifiers;
                let chord = mods.control_key() && mods.shift_key();
                if !first || !(self.gaming.on || chord && self.chords()) || !self.on_picture() {
                    return false;
                }
                self.lock_pointer(true);
                // The click of the chord is not the session's, as any other is.
                chord
            }
            WindowEvent::Focused(false) => {
                if locked && p.mouse_buttons != 0 {
                    self.press_locked(0);
                }
                self.lock_pointer(false);
                self.gaming.away = self.gaming.on;
                false
            }
            WindowEvent::Focused(true) => {
                if std::mem::take(&mut self.gaming.away) && self.may_lock() {
                    self.hold_all(true);
                }
                false
            }
            _ => false,
        }
    }

    /// Whether the pointer is over the picture, and may be locked to it.
    pub(super) fn on_picture(&self) -> bool {
        self.may_lock()
            && self.primary.as_ref().is_some_and(|p| {
                let (x, y) = p.pointer_logical;
                let scale = (p.window.scale_factor() as f32).max(0.1);
                let size = surface::size(&p.window);
                let (width, height) = (size.width as f32 / scale, size.height as f32 / scale);
                p.chrome.hit_test(x, y, width, height) == ChromeHit::None
                    && self.front.ui.hit_test(x, y) == HitResult::PassThrough
            })
    }

    /// Whether the chords are the program's own.
    pub(super) fn chords(&self) -> bool {
        self.front.ui.state.on("keyboard_shortcuts")
    }

    /// Hold `buttons` with the pointer locked, where the mouse went to before.
    fn press_locked(&mut self, buttons: u32) {
        self.tell_way();
        if let Some(p) = self.primary.as_mut() {
            p.mouse_buttons = buttons;
        }
        self.front
            .send_control(encoder::mouse_relative(0, 0, buttons, 0));
    }

    /// Take a key that begins or ends the mode, or the whole screen alone; whether it was one.
    pub(super) fn own_key(&mut self, event: &KeyEvent, held: ModifierMask) -> bool {
        if event.state != ElementState::Pressed || self.front.mode != FrontMode::Streaming {
            return false;
        }
        let escape = event.physical_key == PhysicalKey::Code(WinitKeyCode::Escape);
        if self.gaming.on {
            if !event.repeat && self.gaming.escapes.third(escape, Instant::now()) {
                self.set_gaming(false);
                return true;
            }
        } else if self.gaming.locked && escape {
            self.lock_pointer(false);
            return true;
        }
        if !(held.ctrl && held.shift && !held.alt && self.chords()) {
            return false;
        }
        match event.physical_key {
            PhysicalKey::Code(WinitKeyCode::KeyX) if self.gaming.on || self.may_lock() => {
                if !event.repeat {
                    self.set_gaming(!self.gaming.on);
                }
                true
            }
            PhysicalKey::Code(WinitKeyCode::KeyF) if !self.gaming.on => {
                if !event.repeat {
                    self.fill_screen(!self.front.grab.is_fullscreen());
                }
                true
            }
            _ => false,
        }
    }

    /// Whether the interface's own chords are the session's.
    pub(super) const fn in_game(&self) -> bool {
        self.gaming.on
    }

    /// The mouse went `by`, in its own counts.
    pub(super) fn went(&mut self, by: (f64, f64)) {
        if !self.gaming.locked || self.front.mode != FrontMode::Streaming {
            return;
        }
        let Some(p) = self.primary.as_ref() else {
            return;
        };
        // The picture may be larger or smaller here than it is in the session.
        let window = surface::size(&p.window).cast::<f32>();
        let scale = self
            .front
            .topology
            .display(PRIMARY_DISPLAY_ID)
            .map_or((1.0, 1.0), |display| {
                let (width, height) = (display.physical_width, display.physical_height);
                let shown = ViewportRect::fit_aspect(window.width, window.height, width, height);
                let of = |there: u32, here: f32| f64::from(there.max(1)) / f64::from(here.max(1.0));
                (of(width, shown.width), of(height, shown.height))
            });
        #[cfg(target_os = "linux")]
        let by = self
            .gaming
            .motion
            .as_ref()
            .map_or(by, |motion| motion.take());
        self.gaming.way.add(by, scale);
    }

    fn tell_way(&mut self) {
        if let Some((x, y)) = self.gaming.way.take() {
            let buttons = self.primary.as_ref().map_or(0, |p| p.mouse_buttons);
            self.front
                .send_control(encoder::mouse_relative(x, y, buttons, 0));
        }
    }

    /// Whether the pointer is the session's alone.
    pub(super) const fn plays_a_game(&self) -> bool {
        self.gaming.on || self.gaming.locked
    }

    /// Say how far the mouse went, and end what the interface, the grab's chord, or the session's end
    /// has ended.
    pub(super) fn tick_game(&mut self) {
        // The last of it may have come after the window heard of it.
        self.went((0.0, 0.0));
        self.tell_way();
        if !self.gaming.on && !self.gaming.locked {
            return;
        }
        if self.front.mode != FrontMode::Streaming || self.interface_open() {
            self.gaming.on = false;
            self.hold_all(false);
        } else if self.gaming.on && !self.gaming.away && !self.front.grab.is_grabbed() {
            self.set_gaming(false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parts_of_a_pixel_are_kept() {
        let mut way = Way::default();
        way.add((1.0, -3.0), (0.5, 0.5));
        assert_eq!(way.take(), Some((0, -1)));
        assert_eq!(way.take(), None);
        way.add((1.0, -1.0), (0.5, 0.5));
        assert_eq!(way.take(), Some((1, -1)));
        way.add((f64::NAN, 1.0), (1.0, 1.0));
        assert_eq!(way.take(), None);
        way.add((1e300, 0.0), (1.0, 1.0));
        assert_eq!(way.take(), Some((i32::MAX, 0)));
    }

    #[test]
    fn three_quick_presses_of_escape_end_the_mode() {
        let start = Instant::now();
        let at = |ms: u64| start + Duration::from_millis(ms);
        let mut escapes = Escapes::default();
        let quick = [0, 300, 600, 900].map(|ms| escapes.third(true, at(ms)));
        assert_eq!(quick, [false, false, true, false]);
        let mut escapes = Escapes::default();
        let slow = [0, 900, 2000, 2100].map(|ms| escapes.third(true, at(ms)));
        assert_eq!(slow, [false, false, false, false]);
        let mut escapes = Escapes::default();
        let between = [true, true, false, true].map(|escape| escapes.third(escape, at(0)));
        assert_eq!(between, [false, false, false, false]);
    }
}
