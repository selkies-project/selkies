/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What hands do in the windows of the displays, before the windows' own handlers see it: fingers on
//! the picture, the wheel, and a button that is held.
//!
//! A finger belongs to what it landed on. On the interface it is the interface's, on the window's bar
//! it presses what is there, and on the picture it is one of the display's [`Fingers`], wherever it
//! goes until it lifts. An X server moves the pointer along with the first finger; that is kept from
//! the session, which would take it for a pointer that holds nothing and end the finger's drag.
//!
//! A button pressed on the picture is the session's until it is released, whatever part of the
//! interface or which display ([`across`]) the pointer is over by then, and a window that loses the
//! focus lets go of it.
//!
//! A pen is one where the session has a tablet ([`pens`]). Elsewhere it is what winit makes of it, a
//! finger on Windows and the pointer on X11 and macOS, and on Wayland the pointer that [`pens`]
//! makes of it, as winit knows no tablets there.

use std::collections::{HashMap, HashSet};

use selkies_client_core::input::fingers::Point;
use selkies_client_core::input::{FingerPhase, Fingers, Turn, Way, Wheel};

use super::across::{Pane, across};
use super::pens::Pens;
use super::*;

/// The hands in every window.
#[derive(Debug, Default)]
pub(super) struct Hands {
    fingers: HashMap<WindowId, Fingers>,
    /// The fingers that are not the interface's, by window, until the system says they are gone.
    landed: HashSet<(WindowId, u64)>,
    wheels: HashMap<WindowId, Wheel>,
    pub(super) pens: Pens,
    /// Whether the button that is held is a click with Control, which is the right button's.
    control_click: bool,
}

/// Whether a press of the left button with these modifiers is what macOS takes for a right click.
fn is_control_click(held: ModifiersState) -> bool {
    held == ModifiersState::CONTROL
}

/// A window that shows a display.
pub(super) struct View {
    /// Its size in points, and its scale.
    pub(super) size: (f32, f32),
    pub(super) scale: f32,
    /// Where the pointer is, in points, and the buttons it holds in the session.
    pointer: Point,
    buttons: u32,
}

/// What the wheel or the touchpad did.
pub(crate) const fn turned(delta: MouseScrollDelta, phase: TouchPhase) -> Turn {
    match (delta, phase) {
        (_, TouchPhase::Ended | TouchPhase::Cancelled) => Turn::Lift,
        (MouseScrollDelta::LineDelta(x, y), _) => Turn::Notches(-x, -y),
        (MouseScrollDelta::PixelDelta(by), _) => Turn::Travel(-(by.x as f32), -(by.y as f32)),
    }
}

impl DesktopApp {
    /// The window `id` as it shows a display; `None` for the primary while it shows no session.
    pub(super) fn view(&self, id: WindowId) -> Option<View> {
        let (window, pointer, buttons) = match (&self.primary, self.secondaries.get(&id)) {
            (_, Some(sec)) => (&sec.window, sec.pointer_logical, sec.mouse_buttons),
            (Some(p), None) if p.window.id() == id && self.front.mode == FrontMode::Streaming => {
                (&p.window, p.pointer_logical, p.mouse_buttons)
            }
            _ => return None,
        };
        let scale = (window.scale_factor() as f32).max(0.1);
        let size = surface::size(window);
        Some(View {
            size: (size.width as f32 / scale, size.height as f32 / scale),
            scale,
            pointer,
            buttons,
        })
    }

    /// The window `window` that shows `display`, as a drag crosses it; `None` where the server has not
    /// said where the display is.
    fn pane(&self, window: &Window, display: &str) -> Option<Pane> {
        let shown = self.front.topology.display(display)?;
        let place = *self.front.host.places.get(display)?;
        let corner = window.inner_position().ok();
        // macOS places windows in points, and winit turns those into pixels by each window's scale.
        let unit = if corner.is_none() || cfg!(target_os = "macos") {
            window.scale_factor().max(0.1)
        } else {
            1.0
        };
        let size = window.inner_size();
        Some(Pane {
            at: corner.map(|at| (f64::from(at.x) / unit, f64::from(at.y) / unit)),
            size: (f64::from(size.width) / unit, f64::from(size.height) / unit),
            stream: (shown.physical_width, shown.physical_height),
            place,
        })
    }

    /// The pixel, beyond the edges of window `id`'s display, of a drag that is on another display.
    fn crossed(&self, id: WindowId, view: &View, at: Point) -> Option<(i32, i32)> {
        let (across_it, down_it) = (0.0..view.size.0, 0.0..view.size.1);
        if self.secondaries.is_empty() || (across_it.contains(&at.0) && down_it.contains(&at.1)) {
            return None;
        }
        let primary = self.primary.iter();
        let primary = primary.map(|p| (p.window.id(), &p.window, PRIMARY_DISPLAY_ID));
        let others = self.secondaries.iter();
        let others = others.map(|(id, sec)| (*id, &sec.window, sec.id.as_str()));
        let (mut own, mut panes) = (None, Vec::new());
        for (window_id, window, display) in primary.chain(others) {
            match self.pane(window, display) {
                Some(pane) if window_id == id => own = Some(pane),
                Some(pane) if window.is_minimized() != Some(true) => panes.push(pane),
                _ => {}
            }
        }
        let own = own?;
        // What a point is in the unit the window's size is in.
        let unit = own.size.0 / f64::from(view.size.0.max(1.0));
        across(
            &own,
            &panes,
            (f64::from(at.0) * unit, f64::from(at.1) * unit),
        )
    }

    /// The pixel of its display a point of window `id` is on, or a neighbor's where a drag left it.
    pub(super) fn pixel(&self, id: WindowId, view: &View, at: Point) -> Option<(i32, i32)> {
        if let Some(on) = self.crossed(id, view, at) {
            return Some(on);
        }
        let (display, split, stream_size) = match self.secondaries.get(&id) {
            Some(sec) => (
                sec.id.as_str(),
                sec.bar_strut.active_split(),
                sec.newest.lock().as_ref().map(|f| (f.width, f.height)),
            ),
            None => (
                PRIMARY_DISPLAY_ID,
                self.primary
                    .as_ref()
                    .and_then(|p| p.bar_strut.active_split()),
                self.front
                    .latest_video
                    .as_ref()
                    .map(|f| (f.width, f.height)),
            ),
        };
        let (width, height) = view.size;
        map_overlay_pointer_to_stream(
            &self.front.topology,
            display,
            at.0,
            at.1,
            width,
            height,
            split,
            stream_size,
        )
    }

    /// How many pixels of its display a point of window `id` stands for.
    fn pixels(&self, id: WindowId, view: &View) -> f32 {
        let display = match self.secondaries.get(&id) {
            Some(sec) => &sec.id,
            None => PRIMARY_DISPLAY_ID,
        };
        self.front.topology.display(display).map_or(1.0, |shown| {
            let across = shown.physical_width as f32 / view.size.0.max(1.0);
            across.max(shown.physical_height as f32 / view.size.1.max(1.0))
        })
    }

    /// What the fingers are to the session: what the user picked, where the program offers it, before
    /// what the session has.
    fn way(&self) -> Way {
        let state = &self.front.ui.state;
        if state.trackpad() {
            Way::Trackpad
        } else if state.device.touch && state.on("touch_scroll") {
            Way::Scroll
        } else if self.front.host.touch {
            Way::Contacts
        } else {
            Way::Direct
        }
    }

    fn pad_speed(&self) -> f32 {
        self.front.ui.state.number("trackpad_speed") as f32
    }

    /// Tell the server on the connection of window `id`'s display.
    pub(super) fn say(&self, id: WindowId, verbs: impl IntoIterator<Item = String>) {
        for verb in verbs {
            match self.secondaries.get(&id) {
                Some(sec) => self.front.tell(&sec.id, &sec.display, verb),
                None => self.front.send_control(verb),
            }
        }
    }

    /// Tell the server what the fingers did, and have the pointer they move on a trackpad drawn.
    fn say_of_fingers(&mut self, id: WindowId, said: Vec<String>) {
        if said.is_empty() || self.secondaries.contains_key(&id) || self.way() != Way::Trackpad {
            self.say(id, said);
            return;
        }
        for verb in said {
            let verb = self.front.number_pointer(verb);
            self.front.send_control(verb);
        }
        if let Some(p) = &self.primary {
            p.window.request_redraw();
        }
    }

    /// Whether the interface or the window's bar has what is at `at`.
    pub(super) fn covered(&self, id: WindowId, at: Point) -> bool {
        !self.secondaries.contains_key(&id)
            && self.front.ui.hit_test(at.0, at.1) != HitResult::PassThrough
    }

    /// Whether the pointer of window `id` is on its bar, which has every button and the wheel there.
    fn is_on_bar(&self, id: WindowId) -> bool {
        self.view(id).is_some_and(|view| {
            let ((x, y), (width, height)) = (view.pointer, view.size);
            match (self.secondaries.get(&id), &self.primary) {
                (Some(sec), _) => sec.chrome.has(x, y, width, height),
                (None, Some(p)) => p.chrome.has(x, y, width, height),
                (None, None) => false,
            }
        })
    }

    /// Opens the system's own menu of window `id` at the pointer, where the system has one for it.
    fn show_menu(&self, id: WindowId) {
        let window = match (self.secondaries.get(&id), &self.primary) {
            (Some(sec), _) => &sec.window,
            (None, Some(p)) => &p.window,
            (None, None) => return,
        };
        if let Some(view) = self.view(id) {
            window.show_window_menu(LogicalPosition::new(view.pointer.0, view.pointer.1));
        }
    }

    /// The window beside `id` whose drag is under way. An X server tells a window the pointer is dragged
    /// into of that too, and the session would take it for a pointer that holds nothing.
    fn holding_beside(&self, id: WindowId) -> Option<WindowId> {
        let primary = self.primary.iter().map(|p| p.window.id());
        let mut others = primary.chain(self.secondaries.keys().copied());
        others.find(|&other| {
            let fingers = self.hands.fingers.get(&other);
            other != id
                && (fingers.is_some_and(Fingers::drags)
                    || self.view(other).is_some_and(|view| view.buttons != 0))
        })
    }

    /// The event as it is to the session: on macOS a click with Control may be a right click, as the
    /// system has it. The session's Control is let go of, or an application would take it for more.
    pub(super) fn as_clicked(&mut self, id: WindowId, mut event: WindowEvent) -> WindowEvent {
        if let WindowEvent::MouseInput { state, button, .. } = &mut event
            && *button == WinitMouseButton::Left
        {
            let ours = match state {
                ElementState::Pressed => self.clicks_with_control(id),
                ElementState::Released => self.hands.control_click,
            };
            self.hands.control_click = ours && *state == ElementState::Pressed;
            if ours {
                *button = WinitMouseButton::Right;
                let said = self.keys.let_go_control();
                self.say(id, said);
            }
        }
        event
    }

    /// Whether a press of the left button in window `id` now is a right click in the session.
    fn clicks_with_control(&self, id: WindowId) -> bool {
        let state = &self.front.ui.state;
        if !state.device.macos || !state.on("mac_ctrl_click_as_right_click") {
            return false;
        }
        match (self.secondaries.get(&id), &self.primary) {
            (Some(sec), _) => is_control_click(sec.modifiers),
            (None, Some(p)) => is_control_click(p.modifiers) && self.on_picture(),
            (None, None) => false,
        }
    }

    /// Take `event` where it is of a hand in the session; whether it was.
    pub(super) fn take_by_hand(
        &mut self,
        event_loop: &ActiveEventLoop,
        id: WindowId,
        event: &WindowEvent,
    ) -> bool {
        if self.made_by_pen(id, event) {
            return true;
        }
        match event {
            WindowEvent::Touch(touch) => self.finger(event_loop, id, touch),
            WindowEvent::CursorMoved { position, .. } => {
                if self.hands.fingers.get(&id).is_some_and(Fingers::any)
                    || self.holding_beside(id).is_some()
                {
                    return true;
                }
                let Some(view) = self.view(id).filter(|view| view.buttons != 0) else {
                    return false;
                };
                let at = position.cast::<f32>();
                self.hold(id, (at.x / view.scale, at.y / view.scale), view.buttons);
                true
            }
            WindowEvent::MouseInput { state, button, .. } => {
                // The one window did not hear that its drag ended.
                if let Some(other) = self.holding_beside(id) {
                    self.let_go(other);
                }
                let Some(view) = self.view(id).filter(|view| view.buttons != 0) else {
                    // The bar takes the left button itself, and nothing on it is the session's.
                    let bars = *button != WinitMouseButton::Left && self.is_on_bar(id);
                    if bars && *button == WinitMouseButton::Right && *state == ElementState::Pressed
                    {
                        self.show_menu(id);
                    }
                    return bars;
                };
                let button = winit_button_to_wire_bit(*button);
                let buttons = match state {
                    ElementState::Pressed => view.buttons | button,
                    ElementState::Released => view.buttons & !button,
                };
                self.hold(id, view.pointer, buttons);
                true
            }
            WindowEvent::MouseWheel { delta, phase, .. } => {
                let view = self.view(id);
                if view.as_ref().is_some_and(|view| view.buttons == 0) && self.is_on_bar(id) {
                    return true;
                }
                let Some(view) = view.filter(|view| !self.covered(id, view.pointer)) else {
                    return false;
                };
                let turned = turned(*delta, *phase);
                let fine = self.front.host.finger_scroll;
                let wheel = self.hands.wheels.entry(id).or_default();
                let said = wheel.turn(turned, view.buttons, fine);
                self.say(id, said);
                true
            }
            WindowEvent::PinchGesture { delta, .. } => {
                let view = self.view(id);
                if view.as_ref().is_some_and(|view| view.buttons == 0) && self.is_on_bar(id) {
                    return true;
                }
                let Some(view) = view.filter(|view| !self.covered(id, view.pointer)) else {
                    return false;
                };
                let fingers = self.hands.fingers.entry(id).or_default();
                let said = fingers.pinch(1.0 + *delta as f32, view.buttons, Instant::now());
                self.say(id, said);
                true
            }
            WindowEvent::Focused(false) => {
                self.let_go(id);
                false
            }
            _ => false,
        }
    }

    /// The pointer of window `id` is at `at` and holds `buttons`, which are the session's.
    fn hold(&mut self, id: WindowId, at: Point, buttons: u32) {
        if let Some(sec) = self.secondaries.get_mut(&id) {
            (sec.pointer_logical, sec.mouse_buttons) = (at, buttons);
        } else if let Some(p) = self.primary.as_mut() {
            (p.pointer_logical, p.mouse_buttons) = (at, buttons);
        }
        let on = self.view(id).and_then(|view| self.pixel(id, &view, at));
        if let Some((x, y)) = on {
            self.say(id, [encoder::mouse_absolute(x, y, buttons, 0)]);
        }
    }

    /// Let go of all that window `id` holds in the session.
    fn let_go(&mut self, id: WindowId) {
        self.lift_pen(id);
        if let Some(fingers) = self.hands.fingers.get_mut(&id) {
            let said = fingers.cancel();
            self.say(id, said);
        }
        if let Some(view) = self.view(id).filter(|view| view.buttons != 0) {
            self.hold(id, view.pointer, 0);
        }
    }

    /// Let go of all that window `id` holds, whose display goes away, or has gone with its connection.
    /// A server on WebRTC keeps what a display's connection held as long as the primary's is there, so
    /// the primary's lets go too.
    pub(super) fn leave(&mut self, id: WindowId) {
        let fingers = self.hands.fingers.get(&id).is_some_and(Fingers::any);
        let holds = fingers || self.view(id).is_some_and(|view| view.buttons != 0);
        self.forget_pen(id);
        self.let_go(id);
        self.hands.fingers.remove(&id);
        self.hands.wheels.remove(&id);
        self.hands.landed.retain(|(window, _)| *window != id);
        if holds {
            self.front.send_control(encoder::mouse_relative(0, 0, 0, 0));
        }
    }

    /// Take a finger in window `id` that is not the interface's; whether it was not.
    fn finger(&mut self, event_loop: &ActiveEventLoop, id: WindowId, touch: &Touch) -> bool {
        let known = (id, touch.id);
        let Some(view) = self.view(id) else {
            // The session ended under it.
            return self.hands.landed.remove(&known) && touch.phase != TouchPhase::Started;
        };
        let at = touch.location.cast::<f32>();
        let at = (at.x / view.scale, at.y / view.scale);
        let phase = match touch.phase {
            TouchPhase::Started => FingerPhase::Landed,
            TouchPhase::Moved => FingerPhase::Moved,
            TouchPhase::Ended => FingerPhase::Lifted,
            TouchPhase::Cancelled => FingerPhase::Canceled,
        };
        match phase {
            FingerPhase::Landed if self.covered(id, at) => return false,
            FingerPhase::Landed => {
                self.front.ui.end_telling();
                self.hands.landed.insert(known);
                if self.press_bar(event_loop, id, at, view.size) {
                    return true;
                }
            }
            FingerPhase::Moved if self.hands.landed.contains(&known) => {}
            FingerPhase::Lifted | FingerPhase::Canceled if self.hands.landed.remove(&known) => {}
            _ => return false,
        }
        let mut fingers = self.hands.fingers.remove(&id).unwrap_or_default();
        let mut said = fingers.set_way(self.way());
        fingers.set_pad(self.pad_speed(), self.pixels(id, &view));
        let pixel = |at| self.pixel(id, &view, at);
        said.extend(fingers.take(Instant::now(), phase, touch.id, at, pixel));
        self.hands.fingers.insert(id, fingers);
        self.say_of_fingers(id, said);
        true
    }

    /// Do what a finger that landed on the bar of window `id` asks for; whether it was the bar. The
    /// edges, which are too thin for a finger, are the picture's, and a bar that is hidden comes out
    /// under the finger and is there for the next.
    fn press_bar(
        &mut self,
        event_loop: &ActiveEventLoop,
        id: WindowId,
        (x, y): Point,
        (width, height): (f32, f32),
    ) -> bool {
        let secondary = self.secondaries.get_mut(&id);
        let (window, chrome) = match (secondary, self.primary.as_mut()) {
            (Some(sec), _) => (&sec.window, &mut sec.chrome),
            (None, Some(p)) => (&p.window, &mut p.chrome),
            (None, None) => return false,
        };
        let hit = chrome.hit_test(x, y, width, height);
        let on_bar = matches!(hit, ChromeHit::Button(_) | ChromeHit::DragTitleBar);
        let mut action = ChromeClickAction::None;
        if on_bar {
            action = chrome.on_left_press(x, y, width, height, Instant::now());
            chrome.on_left_release();
        } else if chrome.on_pointer_move(x, y, width, height) {
            window.request_redraw();
        }
        // The system moves a window with the pointer alone, so a finger that holds the bar does nothing.
        if on_bar {
            if self.secondaries.contains_key(&id) {
                self.handle_secondary_chrome(id, action);
            } else {
                self.handle_chrome_action(event_loop, action);
            }
        }
        on_bar
    }

    /// Whether a finger is on a picture, or what it did there is not over.
    pub(super) fn hands_are_down(&self) -> bool {
        self.hands.fingers.values().any(Fingers::is_at_work)
    }

    /// Say what the fingers owe by `now`: the end of a click, a long press, the contacts again.
    pub(super) fn tick_hands(&mut self, event_loop: &ActiveEventLoop, now: Instant) {
        self.tick_pens(event_loop);
        // Without a picture to hold anything on, what was held is let go of where the pointer is.
        if self.front.mode != FrontMode::Streaming
            && let Some(p) = self.primary.as_mut()
            && std::mem::take(&mut p.mouse_buttons) != 0
        {
            self.front.send_control(encoder::mouse_relative(0, 0, 0, 0));
        }
        let ids: Vec<_> = self.hands.fingers.keys().copied().collect();
        for id in ids {
            if self.view(id).is_none() {
                self.let_go(id);
                self.hands.fingers.remove(&id);
                self.hands.wheels.remove(&id);
                continue;
            }
            let way = self.way();
            if let Some(fingers) = self.hands.fingers.get_mut(&id) {
                let mut said = fingers.set_way(way);
                said.extend(fingers.tick(now));
                self.say_of_fingers(id, said);
            }
        }
    }
}
