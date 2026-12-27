/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Pens over the windows of the session, with their pressure, tilt, eraser, and barrel, where the
//! server has a tablet for them. Whose a pen is and what the server is told is [`Pen`]'s to know;
//! elsewhere, on the client's interface, and while the pointer is locked, a pen stays what `winit`
//! makes of it.
//!
//! `winit` knows no pen: it makes a pointer of one on X11 and macOS, a finger on Windows, and
//! nothing on Wayland. [`System`] hears of the pen from the system itself, ahead of `winit`, and
//! each [`Report`] says which event `winit` makes of the same thing ([`Made`]). Where the session
//! took the report, that event is dropped as it comes; where the session did not and `winit` makes
//! none, the window is given a pointer's event for it, so that a pen is a mouse there too.

use std::collections::VecDeque;

use selkies_client_core::input::fingers::{Pixel, Point};
use selkies_client_core::input::{Nib, Pen};
use selkies_ui::contract::SessionRole;

use super::*;

#[cfg(target_os = "macos")]
#[path = "pens/mac.rs"]
mod system;
#[cfg(windows)]
#[path = "pens/windows.rs"]
mod system;
#[cfg(target_os = "linux")]
mod wayland;
#[cfg(target_os = "linux")]
mod x11;

/// The pens of an X server or of a Wayland compositor, whichever has the windows.
#[cfg(target_os = "linux")]
mod system {
    use super::{EventLoopProxy, Report, Window, wayland, x11};

    /// The two; the one that does not have the windows is never asked.
    #[derive(Debug, Default)]
    pub struct System {
        wayland: wayland::System,
        x11: x11::System,
    }

    impl System {
        /// Hear of the pens over `windows` from now on. An X server's matter only once the session
        /// `takes` them, and a Wayland compositor's `wake` the loop.
        pub fn watch(&mut self, windows: &[&Window], takes: bool, wake: &EventLoopProxy<()>) {
            self.wayland.watch(windows, wake);
            if takes {
                self.x11.watch(windows);
            }
        }

        /// What was heard of the pens; `sure` waits for what an X server has to say.
        pub fn heard(&mut self, sure: bool) -> Vec<Report> {
            let mut reports = self.x11.heard(sure);
            reports.extend(self.wayland.heard());
            reports
        }
    }
}

use system::System;

/// No other system's pens are read.
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
mod system {
    use super::{EventLoopProxy, Report, Window};

    /// See the desktops' form.
    #[derive(Debug, Default)]
    pub struct System(());

    impl System {
        /// See the desktops' form.
        pub const fn watch(
            &mut self,
            _windows: &[&Window],
            _takes: bool,
            _wake: &EventLoopProxy<()>,
        ) {
        }

        /// See the desktops' form.
        pub const fn heard(&mut self, _sure: bool) -> Vec<Report> {
            Vec::new()
        }
    }
}

/// How long `winit` may take to tell of what the pen did.
const LATE: Duration = Duration::from_secs(1);
/// How far, in pixels, `winit` may put the pointer from where the pen is. An X server rounds what it
/// says of the one otherwise than what it says of the other.
const NEAR: f64 = 1.5;
/// The most events of `winit`'s that are waited for.
const MOST: usize = 256;

/// What `winit` makes of what a pen did.
#[cfg_attr(
    not(all(test, any(target_os = "linux", target_os = "macos"))),
    expect(dead_code, reason = "no system has all of these")
)]
#[derive(Clone, Copy, Debug, PartialEq)]
enum Made {
    /// The pointer moved to where the pen is.
    Move,
    /// A button of the pointer went down, or up.
    Button(WinitMouseButton, bool),
    /// A finger of this number did it.
    Finger(u64),
    /// Nothing, of a pen that is there or of its button that went down, or up.
    Itself(Option<(WinitMouseButton, bool)>),
}

/// Every pen there is.
#[cfg(any(target_os = "linux", target_os = "macos"))]
const ANY: u32 = u32::MAX;

/// What the system said of a pen.
#[derive(Clone, Copy, Debug)]
struct Report {
    /// The window, as [`WindowId`] has it for a number, or 0 for that of the last report, and the
    /// pixel of its inside.
    window: u64,
    /// Which pen it is, where there may be several, or [`ANY`].
    tool: u32,
    at: (f64, f64),
    /// What the pen reports; `None` as it leaves the range.
    nib: Option<Nib>,
    /// The system's clock, in milliseconds.
    ms: u32,
    made: Made,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl Report {
    /// Nothing is heard of the pens from here on: whatever one does has ended.
    const GONE: Self = Self {
        window: 0,
        tool: ANY,
        at: (0.0, 0.0),
        nib: None,
        ms: 0,
        made: Made::Move,
    };
}

/// What a pen is over.
#[derive(Clone, Copy, Debug, Default)]
struct Under {
    /// The pixel of the display.
    pixel: Option<Pixel>,
    /// The point of the window.
    point: Point,
    /// Whether the client's own interface is there.
    covered: bool,
}

/// The pen in the windows.
#[derive(Debug, Default)]
pub(super) struct Pens {
    system: System,
    pen: Pen,
    /// The window the pen was heard of in.
    window: Option<WindowId>,
    /// The events `winit` has yet to tell of the session's pen.
    made: VecDeque<(Instant, WindowId, (f64, f64), Made)>,
    /// The fingers that are the session's pens.
    fingers: Vec<u64>,
    /// The pen that touches, which has the session until it lifts.
    holds: Option<u32>,
    /// What the windows are given of a pen that is not the session's.
    given: Vec<(WindowId, WindowEvent)>,
    /// Whether they are being given it.
    giving: bool,
    /// The buttons the windows were given as down.
    pressed: Vec<(WindowId, WinitMouseButton)>,
}

impl Pens {
    /// Whether `event` of window `id` is one that `winit` made of the session's pen.
    fn made(&mut self, id: WindowId, event: &WindowEvent) -> bool {
        let is = |&(_, window, at, made): &(Instant, WindowId, (f64, f64), Made)| {
            window == id
                && match event {
                    WindowEvent::CursorMoved { position, .. } => {
                        (position.x - at.0).abs() < NEAR && (position.y - at.1).abs() < NEAR
                    }
                    WindowEvent::MouseInput { state, button, .. } => {
                        made == Made::Button(*button, *state == ElementState::Pressed)
                    }
                    _ => false,
                }
        };
        if let WindowEvent::Touch(touch) = event {
            return self.fingers.contains(&touch.id);
        }
        while self
            .made
            .front()
            .is_some_and(|made| made.0.elapsed() > LATE)
        {
            self.made.pop_front();
        }
        let Some(found) = self.made.iter().position(is) else {
            return false;
        };
        // One place may be told of twice, a button once.
        let button = matches!(event, WindowEvent::MouseInput { .. });
        self.made.drain(..found + usize::from(button));
        true
    }

    /// The window that a stroke of the session's is held in, wherever the pen is by now.
    pub(super) fn stroke(&self) -> Option<WindowId> {
        self.window.filter(|_| self.pen.drags())
    }

    /// Let go of the system's connection, which ends with the event loop.
    pub(super) fn close(&mut self) {
        self.system = System::default();
    }

    /// Have window `id` told of `report` as of a pointer, where `winit` does not.
    fn give(&mut self, id: WindowId, report: &Report) {
        let device_id = DeviceId::dummy();
        let turned = |state, button| WindowEvent::MouseInput {
            device_id,
            state,
            button,
        };
        if report.nib.is_none() {
            // A tablet that is unplugged says nothing of the buttons it held.
            for (id, button) in self.pressed.drain(..) {
                self.given
                    .push((id, turned(ElementState::Released, button)));
            }
        }
        let Made::Itself(button) = report.made else {
            return;
        };
        if report.nib.is_none() {
            self.given.push((id, WindowEvent::CursorLeft { device_id }));
            return;
        }
        let position = PhysicalPosition::new(report.at.0, report.at.1);
        let moved = WindowEvent::CursorMoved {
            device_id,
            position,
        };
        self.given.push((id, moved));
        if let Some((button, down)) = button {
            self.pressed.retain(|pressed| *pressed != (id, button));
            let state = if down {
                self.pressed.push((id, button));
                ElementState::Pressed
            } else {
                ElementState::Released
            };
            self.given.push((id, turned(state, button)));
        }
    }

    /// Wait for what `winit` makes of `report`, or no longer.
    fn expect(&mut self, id: WindowId, report: &Report, ours: bool) {
        if !ours {
            self.give(id, report);
        }
        if let Made::Finger(finger) = report.made {
            self.fingers.retain(|known| *known != finger);
            if ours && report.nib.is_some() {
                self.fingers.push(finger);
            }
        } else if ours && report.nib.is_some() && !matches!(report.made, Made::Itself(_)) {
            if self.made.len() >= MOST {
                self.made.pop_front();
            }
            self.made
                .push_back((Instant::now(), id, report.at, report.made));
        }
    }
}

/// Whether `report` is of a pen that has to wait, as another one touches; `holds` is that one.
fn waits(holds: &mut Option<u32>, report: &Report) -> bool {
    let of_all = report.window == 0 && report.nib.is_none();
    if !of_all && holds.is_some_and(|tool| tool != report.tool) {
        return true;
    }
    let touches = report.nib.is_some_and(|nib| nib.contact);
    *holds = touches.then_some(report.tool);
    false
}

impl DesktopApp {
    /// Whether the session takes a pen as one, of this client.
    fn takes_pens(&self) -> bool {
        let state = &self.front.ui.state.snapshot;
        let watches = state.role == SessionRole::Viewer && !state.viewer_grants.input;
        let locked =
            self.front.grab.is_grabbed() && state.input_ownership == InputOwnership::GamingLock;
        self.front.host.pen && !watches && !locked
    }

    /// What is at `at` of window `id`; `None` for a window that shows nothing of the session.
    fn under_pen(&self, id: WindowId, at: (f64, f64)) -> Option<Under> {
        let view = self.view(id)?;
        let point = (at.0 as f32 / view.scale, at.1 as f32 / view.scale);
        let chrome = match (self.secondaries.get(&id), &self.primary) {
            (Some(sec), _) => &sec.chrome,
            (None, Some(p)) => &p.chrome,
            (None, None) => return None,
        };
        let bar = match chrome.hit_test(point.0, point.1, view.size.0, view.size.1) {
            ChromeHit::None => false,
            // The pointer pulls these, and the finger `winit` makes of a pen on Windows does not.
            ChromeHit::Resize(_) => !cfg!(windows),
            ChromeHit::Button(_) | ChromeHit::DragTitleBar => true,
        };
        Some(Under {
            pixel: self.pixel(id, &view, point),
            point,
            covered: bar || self.covered(id, point),
        })
    }

    /// Take what the system says of the pen by now; `sure` waits for what it says of all that
    /// `winit` was told already.
    fn read_pens(&mut self, sure: bool) {
        let reports = self.hands.pens.system.heard(sure);
        if reports.is_empty() {
            return;
        }
        if !self.takes_pens() {
            for report in &reports {
                let pens = &mut self.hands.pens;
                pens.give(WindowId::from(report.window), report);
            }
            return;
        }
        for report in reports {
            self.pen_did(&report);
        }
        let mut said = Vec::new();
        self.hands.pens.pen.flush(&mut said);
        if let Some(id) = self.hands.pens.window {
            self.say(id, said);
        }
    }

    fn pen_did(&mut self, report: &Report) {
        let id = match (report.window, self.hands.pens.window) {
            // The system does not say where it left.
            (0, None) => return,
            (0, Some(id)) => id,
            (window, _) => WindowId::from(window),
        };
        if waits(&mut self.hands.pens.holds, report) {
            self.hands.pens.expect(id, report, true);
            return;
        }
        if self.hands.pens.window != Some(id) {
            if report.nib.is_none() {
                // It is in another window by now.
                self.hands.pens.give(id, report);
                return;
            }
            self.end_pen();
            self.hands.pens.window = Some(id);
        }
        let under = self.under_pen(id, report.at);
        let nib = report.nib.filter(|_| under.is_some());
        let Under {
            pixel,
            point,
            covered,
        } = under.unwrap_or_default();
        let mut said = Vec::new();
        let pens = &mut self.hands.pens;
        let ours = pens.pen.take(report.ms, nib, pixel, covered, &mut said);
        pens.expect(id, report, ours);
        self.say(id, said);
        if ours && nib.is_some() {
            self.pen_points(id, point);
        }
    }

    /// Have the window's bar and its pointer follow the pen, as they do the mouse.
    fn pen_points(&mut self, id: WindowId, at: Point) {
        if let Some(sec) = self.secondaries.get_mut(&id) {
            let (width, height, _) = sec.size();
            sec.pointer_logical = at;
            if sec.chrome.on_pointer_move(at.0, at.1, width, height) {
                sec.window.request_redraw();
            }
            self.sync_secondary_cursor(id);
        } else if let Some(p) = self.primary.as_mut().filter(|p| p.window.id() == id) {
            let scale = (p.window.scale_factor() as f32).max(0.1);
            let size = surface::size(&p.window);
            let (width, height) = (size.width as f32 / scale, size.height as f32 / scale);
            p.pointer_logical = at;
            if p.chrome.on_pointer_move(at.0, at.1, width, height) {
                p.window.request_redraw();
            }
            self.sync_primary_cursor();
        }
    }

    /// Whether `event` of window `id` is what `winit` made of a pen the session has. A pointer that
    /// something else moves takes the pen's place, but not in the middle of its stroke.
    pub(super) fn made_by_pen(&mut self, id: WindowId, event: &WindowEvent) -> bool {
        let moved = matches!(event, WindowEvent::CursorMoved { .. });
        let left = matches!(event, WindowEvent::CursorLeft { .. });
        let made = matches!(
            event,
            WindowEvent::MouseInput { .. } | WindowEvent::Touch(_)
        );
        if self.hands.pens.giving || !(moved || left || made) || !self.takes_pens() {
            return false;
        }
        self.read_pens(false);
        if self.hands.pens.made(id, event) {
            return true;
        }
        // The system is waited for where that matters: a pen is there, or a button may be its.
        if made || self.hands.pens.pen.near() {
            self.read_pens(true);
            if self.hands.pens.made(id, event) {
                return true;
            }
        }
        let pens = &mut self.hands.pens;
        // A finger moves no pen, and where it is one, the system says when it leaves.
        if cfg!(windows) || !pens.pen.near() {
            return false;
        }
        if pens.pen.drags() {
            return moved;
        }
        if moved || (left && pens.window == Some(id)) {
            self.end_pen();
        }
        false
    }

    /// Lift the pen in the session, whatever it does.
    fn end_pen(&mut self) {
        let mut said = Vec::new();
        self.hands.pens.pen.cancel(&mut said);
        self.hands.pens.holds = None;
        if let Some(id) = self.hands.pens.window {
            self.say(id, said);
        }
    }

    /// Lift the pen where it is in window `id`.
    pub(super) fn lift_pen(&mut self, id: WindowId) {
        if self.hands.pens.window == Some(id) {
            self.end_pen();
        }
    }

    /// Lift the pen where it is in window `id`, whose display goes away. The primary's connection
    /// says so as well, for a server that keeps the pen of one connection for all of a client's.
    pub(super) fn forget_pen(&mut self, id: WindowId) {
        if self.hands.pens.window != Some(id) {
            return;
        }
        let mut said = Vec::new();
        self.hands.pens.pen.cancel(&mut said);
        if let Some(gone) = said.last().filter(|_| self.secondaries.contains_key(&id)) {
            self.front.send_control(gone.clone());
        }
        self.say(id, said);
        self.hands.pens.window = None;
    }

    /// Read the pens, and listen for them in the windows there are now.
    pub(super) fn tick_pens(&mut self, event_loop: &ActiveEventLoop) {
        let gone = (self.hands.pens.window).is_some_and(|id| self.view(id).is_none());
        let takes = self.takes_pens();
        if gone || (!takes && self.hands.pens.window.is_some()) {
            self.end_pen();
            let pens = &mut self.hands.pens;
            pens.window = None;
            pens.fingers.clear();
            pens.made.clear();
        }
        self.read_pens(false);
        let given = std::mem::take(&mut self.hands.pens.given);
        if !given.is_empty() {
            self.hands.pens.giving = true;
            for (id, event) in given {
                self.window_event(event_loop, id, event);
            }
            self.hands.pens.giving = false;
        }
        let primary = self.primary.iter().map(|p| &*p.window);
        let others = self.secondaries.values().map(|sec| &*sec.window);
        let windows: Vec<&Window> = primary.chain(others).collect();
        self.hands.pens.system.watch(&windows, takes, &self.wake);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report(tool: u32, contact: Option<bool>) -> Report {
        Report {
            window: 7,
            tool,
            at: (3.0, 4.0),
            nib: contact.map(|contact| Nib {
                contact,
                ..Nib::default()
            }),
            ms: 0,
            made: Made::Finger(u64::from(tool)),
        }
    }

    #[test]
    fn the_pen_that_touches_has_the_session_until_it_lifts() {
        let mut holds = None;
        let mut turn = |tool, contact| waits(&mut holds, &report(tool, contact));
        assert!(!turn(1, Some(false)) && !turn(2, Some(false)), "they hover");
        assert!(!turn(1, Some(true)));
        assert!(turn(2, Some(true)) && turn(2, Some(false)) && turn(2, None));
        assert!(!turn(1, Some(false)), "it lifts");
        assert!(!turn(2, Some(true)) && turn(1, Some(false)));
        let all = Report {
            window: 0,
            ..report(3, None)
        };
        assert!(!waits(&mut holds, &all), "all of them went");
        assert_eq!(holds, None);
    }

    #[test]
    fn what_a_lost_tablet_held_on_the_interface_is_let_go_of() {
        let (mut pens, id) = (Pens::default(), WindowId::from(7));
        let itself = |button, contact| Report {
            made: Made::Itself(button),
            ..report(1, contact)
        };
        let left = WinitMouseButton::Left;
        pens.give(id, &itself(Some((left, true)), Some(true)));
        pens.given.clear();
        pens.give(id, &itself(None, None));
        let [
            (_, WindowEvent::MouseInput { state, button, .. }),
            (_, last),
        ] = &pens.given[..]
        else {
            panic!("{:?}", pens.given);
        };
        assert_eq!((*state, *button), (ElementState::Released, left));
        assert!(matches!(last, WindowEvent::CursorLeft { .. }));
    }
}
