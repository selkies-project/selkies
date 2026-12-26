/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The fingers on a display's picture, as what the server is told of them: direct touch as the page
//! has it (`web/selkies-web-core/lib/input.ts`).
//!
//! A tap clicks where it is; a drag holds the left button from where the finger landed, so it takes
//! hold of what was touched; a finger that rests is a right click. Two fingers scroll, the content
//! following them, or pinch, which is the wheel with Control held, both with the pointer between
//! them. A drag that a second finger joins stays held until the two become a scroll or a pinch, or
//! its own finger lifts; a third finger lets go of everything, and no finger of a touch that had
//! more than one clicks.
//!
//! A server whose session has a touchscreen says so (`touch` of `DISPLAY_CONFIG_UPDATE`). There each
//! finger is a contact of its own ([`Way::Contacts`]): a `tc` message names every finger that
//! is down, as each lands, moves, and lifts, and again every [`REPEAT`] while they rest, since the
//! server takes away the fingers of a client it has not heard of for two seconds.
//!
//! The user may have it otherwise ([`Way`]): one finger scrolls where it would drag, or the glass is
//! a trackpad. On that a finger moves the pointer by what it travels, the faster the farther, and
//! from wherever it lands. A tap clicks and holds the button a moment longer, in which a finger that
//! lands takes it over and drags; two fingers scroll and pinch as they do otherwise; a tap of two, or
//! one finger that rested, is a right click, and a tap of three a middle one.
//!
//! [`Fingers`] knows nothing of windows. Positions come in points, with a function from a point to
//! the pixel of the display; time comes with each call, and what waits for it ([`Fingers::tick`]) is
//! a click's end, the long press, the end of a pinch's Control, and the repeated contacts.

use std::fmt::Write as _;
use std::time::{Duration, Instant};

use super::encoder::{
    MOUSE_BUTTON_MIDDLE, MOUSE_BUTTON_PRIMARY, MOUSE_BUTTON_SECONDARY, key_down, key_up,
    mouse_absolute, mouse_relative,
};
use super::wheel::{notches, turn};

/// How far a finger moves, in points, before it drags rather than taps.
const TAP: f32 = 10.0;
/// How long a finger rests, and how far it may drift, before it is a right click.
const LONG: Duration = Duration::from_millis(750);
const LONG_DRIFT: f32 = 15.0;
/// How long a tap and a long press hold their button.
const TAP_HELD: Duration = Duration::from_millis(10);
const LONG_HELD: Duration = Duration::from_millis(50);
/// How far two fingers move before they scroll or pinch.
const SLOP: f32 = 10.0;
/// How far one of two goes before the other is taken to rest. The system tells of one finger at a
/// time, so two that go the same way look like a pinch until the second is heard of.
const ALONE: f32 = 30.0;
/// The travel that is a notch of the wheel.
const NOTCH: f32 = 50.0;
/// The change of the fingers' spacing that is a notch: five of them double it.
const PINCH: f32 = 1.14;
/// How long the Control of a pinch outlives its last notch.
const CONTROL: Duration = Duration::from_millis(200);
const CONTROL_KEY: u32 = 0xffe3;
/// How often the contacts are said again.
pub const REPEAT: Duration = Duration::from_millis(500);
/// The most fingers followed at once.
const MOST: usize = 16;

/// How long a tap on the trackpad holds its button, for a finger that lands to drag with it.
const PAD_HELD: Duration = Duration::from_millis(180);
/// How long the last finger of several moves no pointer: they never lift together, and it rolls.
const HAND_OVER: Duration = Duration::from_millis(200);
/// The paces of a finger, in points a millisecond, up to which the pointer goes as far as the finger
/// and from which it goes [`FASTEST`] times as far.
const SLOW: f32 = 0.15;
const FAST: f32 = 1.2;
const FASTEST: f32 = 3.0;
/// Over how many milliseconds a finger's pace is evened out.
const EVENED: f32 = 25.0;

/// What the fingers are to the session.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Way {
    /// A tap clicks and a drag drags, where the finger is.
    #[default]
    Direct,
    /// The same, but one finger that moves scrolls.
    Scroll,
    /// Contacts, for a session with a touchscreen.
    Contacts,
    /// The glass is a trackpad.
    Trackpad,
}

/// What the fingers on a trackpad are at.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum At {
    /// One moves the pointer.
    #[default]
    Moving,
    /// One moves it with the button that a tap still held.
    Dragging,
    /// Two, or three.
    Several,
    /// They have clicked, or are too many: nothing more comes of them.
    Done,
}

/// The trackpad.
#[derive(Clone, Copy, Debug)]
struct Pad {
    /// What the user has the pointer's travel multiplied by, and the pixels a point stands for.
    speed: f32,
    scale: f32,
    at: At,
    /// Where the finger that moves the pointer was, when, and its pace in points a millisecond.
    last: Option<(Point, Instant)>,
    pace: Option<f32>,
    /// What is short of a pixel.
    left: Point,
    /// Until when the finger that is left moves nothing.
    waits: Option<Instant>,
}

impl Default for Pad {
    fn default() -> Self {
        Self {
            speed: 1.0,
            scale: 1.0,
            at: At::default(),
            last: None,
            pace: None,
            left: (0.0, 0.0),
            waits: None,
        }
    }
}

/// How much farther than the finger the pointer goes at `pace`.
fn gain(pace: f32) -> f32 {
    let along = ((pace - SLOW) / (FAST - SLOW)).clamp(0.0, 1.0);
    1.0 + (FASTEST - 1.0) * along * along * (3.0 - 2.0 * along)
}

/// A point of the window.
pub type Point = (f32, f32);
/// A pixel of the display.
pub type Pixel = (i32, i32);

/// What a finger did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FingerPhase {
    Landed,
    Moved,
    Lifted,
    /// Taken away by the system, which clicks nothing.
    Canceled,
}

/// A finger on the glass.
#[derive(Clone, Copy, Debug)]
struct Finger {
    id: u64,
    landed: Point,
    at: Point,
    since: Instant,
    /// The pixel it landed on, or is on for a contact.
    pixel: Pixel,
    /// Its long press has clicked.
    clicked: bool,
    /// It went farther than a tap does, on a trackpad.
    moved: bool,
}

impl Finger {
    fn travel(&self) -> f32 {
        distance(self.landed, self.at)
    }
}

/// One finger that scrolls: which, where it was, and what is short of a notch.
#[derive(Clone, Copy, Debug)]
struct Glide {
    id: u64,
    last: Point,
    left: Point,
    across: bool,
    down: bool,
}

/// What two fingers do together.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Pinch,
    /// Along which axes: a scroll that is mostly along one keeps to it.
    Scroll {
        across: bool,
        down: bool,
    },
}

/// Two fingers.
#[derive(Clone, Copy, Debug)]
struct Pair {
    /// Where the two were as the second landed.
    from: (Point, Point),
    middle: Point,
    span: f32,
    kind: Option<Kind>,
    /// What is short of a notch.
    left: Point,
    zoom: f32,
}

impl Pair {
    fn of(a: Point, b: Point) -> Self {
        Self {
            from: (a, b),
            middle: middle(a, b),
            span: distance(a, b),
            kind: None,
            left: (0.0, 0.0),
            zoom: 0.0,
        }
    }
}

fn distance(a: Point, b: Point) -> f32 {
    (a.0 - b.0).hypot(a.1 - b.1)
}

fn middle(a: Point, b: Point) -> Point {
    (f32::midpoint(a.0, b.0), f32::midpoint(a.1, b.1))
}

/// The fingers of one window.
#[derive(Debug, Default)]
pub struct Fingers {
    way: Way,
    pad: Pad,
    /// Those on the glass, in the order they landed.
    down: Vec<Finger>,
    /// The most at once since the first of them landed.
    most: usize,
    /// The system took one the touch belonged to: nothing more comes of it.
    lost: bool,
    /// The finger that drags, and the one that did when another joined.
    drags: Option<u64>,
    joined: Option<u64>,
    pair: Option<Pair>,
    glide: Option<Glide>,
    /// The finger whose long press is awaited.
    rests: Option<u64>,
    pointer: Pixel,
    buttons: u32,
    /// The buttons a click lets go of, and when.
    click: Option<(Instant, u32)>,
    /// The part of a notch a touchpad's pinch has gone.
    pinched: f32,
    /// When the Control a pinch holds is let go of.
    control: Option<Instant>,
    /// When the contacts were said last, and the number of that message.
    said: Option<Instant>,
    number: u64,
}

impl Fingers {
    /// Two fingers on a touchpad, which the system follows itself, changed the size of what they hold
    /// to `scale` times what it was, while the mouse holds `buttons`.
    pub fn pinch(&mut self, scale: f32, buttons: u32, now: Instant) -> Vec<String> {
        let mut said = Vec::new();
        if scale.is_finite() && scale > 0.0 {
            self.pinched += (scale.ln() / PINCH.ln()).clamp(-100.0, 100.0);
            let steps = notches(&mut self.pinched, 1.0);
            self.zoom(steps, buttons, now, &mut said);
        }
        said
    }

    /// Zooms in by `steps`: the wheel with Control held, which outlives the last of them a little.
    fn zoom(&mut self, steps: i32, buttons: u32, now: Instant, said: &mut Vec<String>) {
        if steps == 0 {
            return;
        }
        if self.control.is_none() {
            said.push(key_down(CONTROL_KEY, 0));
        }
        self.control = Some(now + CONTROL);
        turn(buttons, -steps, 0, said);
    }

    /// What the fingers are from now on; what they did another way ends.
    pub fn set_way(&mut self, way: Way) -> Vec<String> {
        if self.way == way {
            return Vec::new();
        }
        let ended = self.cancel();
        self.way = way;
        ended
    }

    /// How far a trackpad moves the pointer: `speed` times what is usual, on a picture that has
    /// `scale` pixels of the display to a point.
    pub fn set_pad(&mut self, speed: f32, scale: f32) {
        self.pad.speed = if speed.is_finite() {
            speed.clamp(0.25, 4.0)
        } else {
            1.0
        };
        self.pad.scale = scale;
    }

    /// Whether a finger is on the picture.
    #[must_use]
    pub fn any(&self) -> bool {
        !self.down.is_empty()
    }

    /// Whether finger `id` is one of these.
    #[must_use]
    pub fn has(&self, id: u64) -> bool {
        self.down.iter().any(|finger| finger.id == id)
    }

    /// Whether they hold a button, and so drag what is under them.
    #[must_use]
    pub const fn drags(&self) -> bool {
        self.drags.is_some()
    }

    /// Finger `id` did something at `at`; what the server is told. `pixel` says which pixel of the
    /// display a point is on, none where it is on none.
    pub fn take(
        &mut self,
        now: Instant,
        phase: FingerPhase,
        id: u64,
        at: Point,
        pixel: impl Fn(Point) -> Option<Pixel>,
    ) -> Vec<String> {
        let mut said = Vec::new();
        if !(at.0.is_finite() && at.1.is_finite()) {
            return said;
        }
        if phase == FingerPhase::Landed {
            // A trackpad is all of the window.
            let on = pixel(at).or((self.way == Way::Trackpad).then_some(self.pointer));
            let Some(pixel) = on.filter(|_| !self.has(id) && self.down.len() < MOST) else {
                return said;
            };
            self.down.push(Finger {
                id,
                landed: at,
                at,
                since: now,
                pixel,
                clicked: false,
                moved: false,
            });
        }
        let Some(nth) = self.down.iter().position(|finger| finger.id == id) else {
            return said;
        };
        if self.way == Way::Contacts {
            match phase {
                FingerPhase::Landed => {}
                FingerPhase::Moved => match pixel(at) {
                    Some(to) if to != self.down[nth].pixel => self.down[nth].pixel = to,
                    _ => return said,
                },
                FingerPhase::Lifted | FingerPhase::Canceled => drop(self.down.remove(nth)),
            }
            said.push(self.contacts(now, phase == FingerPhase::Canceled));
            return said;
        }
        // The system does not say where one it took is.
        if phase != FingerPhase::Canceled {
            self.down[nth].at = at;
        }
        if self.way == Way::Trackpad {
            match phase {
                FingerPhase::Landed => self.pad_landed(now, &mut said),
                FingerPhase::Moved => self.pad_moved(now, nth, &mut said),
                FingerPhase::Lifted => self.pad_lifted(now, nth, false, &mut said),
                FingerPhase::Canceled => self.pad_lifted(now, nth, true, &mut said),
            }
            return said;
        }
        match phase {
            FingerPhase::Landed => self.landed(&mut said),
            FingerPhase::Moved => self.moved(now, nth, &pixel, &mut said),
            FingerPhase::Lifted => self.lifted(now, nth, false, &pixel, &mut said),
            FingerPhase::Canceled => self.lifted(now, nth, true, &pixel, &mut said),
        }
        said
    }

    /// Whether something comes due by itself: a finger is down, or what one did is not over.
    #[must_use]
    pub fn is_at_work(&self) -> bool {
        !self.down.is_empty() || self.click.is_some() || self.control.is_some()
    }

    /// What has come due by `now`.
    pub fn tick(&mut self, now: Instant) -> Vec<String> {
        let mut said = Vec::new();
        if self.click.is_some_and(|(until, _)| until <= now) {
            self.end_click(&mut said);
        }
        if self.control.is_some_and(|until| until <= now) {
            self.end_control(&mut said);
        }
        if let Some(finger) = self
            .rests
            .and_then(|id| self.down.iter_mut().find(|finger| finger.id == id))
            && now.duration_since(finger.since) >= LONG
        {
            finger.clicked = true;
            self.pointer = finger.pixel;
            self.rests = None;
            self.press(now, MOUSE_BUTTON_SECONDARY, LONG_HELD, &mut said);
        }
        if self.way == Way::Contacts
            && !self.down.is_empty()
            && self.said.is_none_or(|at| now.duration_since(at) >= REPEAT)
        {
            said.push(self.contacts(now, false));
        }
        said
    }

    /// Take every finger away, and let go of what they hold. One that is still on the glass counts
    /// again once it lands anew.
    pub fn cancel(&mut self) -> Vec<String> {
        let mut said = Vec::new();
        if self.way == Way::Contacts && !self.down.is_empty() {
            self.down.clear();
            said.push(self.contacts(Instant::now(), true));
        }
        self.end_control(&mut said);
        if self.buttons != 0 {
            self.buttons = 0;
            self.point(&mut said);
        }
        *self = Fingers {
            way: self.way,
            pad: Pad {
                speed: self.pad.speed,
                scale: self.pad.scale,
                ..Pad::default()
            },
            number: self.number,
            pointer: self.pointer,
            ..Fingers::default()
        };
        said
    }

    /// Every finger that is down (`tc,<canceled>[,<finger>,<x>,<y>]...,<number>`).
    fn contacts(&mut self, now: Instant, canceled: bool) -> String {
        self.said = Some(now);
        self.number += 1;
        let mut said = format!("tc,{}", u8::from(canceled));
        for finger in &self.down {
            let (x, y) = finger.pixel;
            let _ = write!(said, ",{},{x},{y}", finger.id & u64::from(u32::MAX));
        }
        let _ = write!(said, ",{}", self.number);
        said
    }

    /// Says where the pointer is and what it holds. A trackpad knows only of the buttons.
    fn point(&self, said: &mut Vec<String>) {
        if self.way == Way::Trackpad {
            said.push(mouse_relative(0, 0, self.buttons, 0));
            return;
        }
        let (x, y) = self.pointer;
        said.push(mouse_absolute(x, y, self.buttons, 0));
    }

    fn press(&mut self, now: Instant, button: u32, held: Duration, said: &mut Vec<String>) {
        self.buttons |= button;
        self.point(said);
        self.click = Some((now + held, button));
    }

    fn end_click(&mut self, said: &mut Vec<String>) {
        if let Some((_, button)) = self.click.take() {
            self.buttons &= !button;
            self.point(said);
        }
    }

    fn end_control(&mut self, said: &mut Vec<String>) {
        if self.control.take().is_some() {
            said.push(key_up(CONTROL_KEY, 0));
        }
    }

    /// Let go of what a drag holds, where the pointer is.
    fn end_drag(&mut self, said: &mut Vec<String>) {
        if self.joined.take().or(self.drags.take()).is_some() {
            self.buttons &= !MOUSE_BUTTON_PRIMARY;
            self.point(said);
        }
    }

    fn landed(&mut self, said: &mut Vec<String>) {
        self.end_click(said);
        self.end_control(said);
        let many = self.down.len();
        if many == 1 {
            (self.most, self.lost) = (0, false);
        }
        self.most = self.most.max(many);
        self.rests = None;
        self.pair = None;
        self.glide = None;
        match self.down[..] {
            [alone] => self.rests = Some(alone.id),
            [a, b] => {
                self.joined = self.drags.take();
                self.pair = Some(Pair::of(a.at, b.at));
            }
            _ => self.end_drag(said),
        }
    }

    fn moved(
        &mut self,
        now: Instant,
        nth: usize,
        pixel: &impl Fn(Point) -> Option<Pixel>,
        said: &mut Vec<String>,
    ) {
        let finger = self.down[nth];
        if self.rests == Some(finger.id) && finger.travel() >= LONG_DRIFT {
            self.rests = None;
        }
        if self.lost {
            return;
        }
        match self.down[..] {
            [a, b] => self.pair_moved(now, a.at, b.at, pixel, said),
            [_] if self.drags == Some(finger.id) => {
                if let Some(to) = pixel(finger.at) {
                    self.pointer = to;
                    self.point(said);
                }
            }
            [_] if self.glide.is_some_and(|glide| glide.id == finger.id) => {
                self.glided(finger.at, said);
            }
            [_] if self.way == Way::Scroll
                && self.most == 1
                && !finger.clicked
                && finger.travel() >= TAP =>
            {
                self.rests = None;
                // The wheel turns what is under the pointer.
                self.pointer = finger.pixel;
                self.point(said);
                let (across, down) = (
                    (finger.at.0 - finger.landed.0).abs(),
                    (finger.at.1 - finger.landed.1).abs(),
                );
                self.glide = Some(Glide {
                    id: finger.id,
                    last: finger.landed,
                    left: (0.0, 0.0),
                    across: down < 2.0 * across,
                    down: across < 2.0 * down,
                });
                self.glided(finger.at, said);
            }
            // One that others left behind is theirs to the end.
            [_] if self.most == 1 && !finger.clicked && finger.travel() >= TAP => {
                self.rests = None;
                self.drags = Some(finger.id);
                self.pointer = finger.pixel;
                self.buttons |= MOUSE_BUTTON_PRIMARY;
                self.point(said);
                if let Some(to) = pixel(finger.at) {
                    self.pointer = to;
                    self.point(said);
                }
            }
            _ => {}
        }
    }

    fn lifted(
        &mut self,
        now: Instant,
        nth: usize,
        canceled: bool,
        pixel: &impl Fn(Point) -> Option<Pixel>,
        said: &mut Vec<String>,
    ) {
        let finger = self.down.remove(nth);
        let rested = self.rests == Some(finger.id);
        let dragged = self.drags == Some(finger.id);
        if canceled && (self.most == 1 || dragged) {
            self.lost = true;
        }
        if self.joined == Some(finger.id) {
            self.end_drag(said);
        } else if dragged {
            if let Some(to) = pixel(finger.at) {
                self.pointer = to;
            }
            self.end_drag(said);
        } else if self.most == 1 && !self.lost && !finger.clicked && finger.travel() < TAP {
            self.pointer = pixel(finger.at).unwrap_or(finger.pixel);
            // A window that was busy hears of a long press and its end at once.
            if rested && now.duration_since(finger.since) >= LONG {
                self.press(now, MOUSE_BUTTON_SECONDARY, LONG_HELD, said);
            } else {
                self.press(now, MOUSE_BUTTON_PRIMARY, TAP_HELD, said);
            }
        }
        self.rests = None;
        self.pair = None;
        self.glide = None;
        if self.down.len() < 2 {
            self.end_control(said);
        }
        if let [left] = self.down[..]
            && self.joined.take() == Some(left.id)
        {
            self.drags = Some(left.id);
        }
    }

    /// The one finger that scrolls is at `at`; the content follows it.
    fn glided(&mut self, at: Point, said: &mut Vec<String>) {
        let Some(glide) = &mut self.glide else {
            return;
        };
        if glide.across {
            glide.left.0 += glide.last.0 - at.0;
        }
        if glide.down {
            glide.left.1 += glide.last.1 - at.1;
        }
        glide.last = at;
        let down = notches(&mut glide.left.1, NOTCH);
        let right = notches(&mut glide.left.0, NOTCH);
        turn(self.buttons, down, right, said);
    }

    fn pad_landed(&mut self, now: Instant, said: &mut Vec<String>) {
        self.end_control(said);
        self.pair = None;
        self.pad.last = None;
        let many = self.down.len();
        self.most = if many == 1 { 1 } else { self.most.max(many) };
        if let [alone] = self.down[..] {
            // The button a tap still holds is this finger's to drag with.
            let held = self
                .click
                .take_if(|(_, button)| *button == MOUSE_BUTTON_PRIMARY);
            self.end_click(said);
            self.pad.at = if held.is_some() {
                At::Dragging
            } else {
                At::Moving
            };
            (self.pad.last, self.pad.pace) = (Some((alone.at, now)), None);
            (self.pad.left, self.pad.waits) = ((0.0, 0.0), None);
            return;
        }
        self.end_click(said);
        self.end_pad_drag(said);
        self.pad.at = if many <= 3 { At::Several } else { At::Done };
        if let [a, b] = self.down[..] {
            self.pair = Some(Pair::of(a.at, b.at));
        }
    }

    /// Let go of the button that a finger on the trackpad drags with.
    fn end_pad_drag(&mut self, said: &mut Vec<String>) {
        if self.buttons & MOUSE_BUTTON_PRIMARY != 0 {
            self.buttons &= !MOUSE_BUTTON_PRIMARY;
            self.point(said);
        }
    }

    fn pad_moved(&mut self, now: Instant, nth: usize, said: &mut Vec<String>) {
        let finger = &mut self.down[nth];
        finger.moved |= finger.travel() >= TAP;
        match self.down[..] {
            [a, b] if self.pad.at == At::Several => {
                self.pair_moved(now, a.at, b.at, &|_| None, said);
            }
            [alone] if matches!(self.pad.at, At::Moving | At::Dragging) => {
                self.pad_travel(now, alone.at, said);
            }
            _ => {}
        }
    }

    /// Move the pointer by what the one finger, now at `at`, has traveled.
    fn pad_travel(&mut self, now: Instant, at: Point, said: &mut Vec<String>) {
        let pad = &mut self.pad;
        let Some((from, since)) = pad.last.replace((at, now)) else {
            return;
        };
        let by = (at.0 - from.0, at.1 - from.1);
        let took = now.duration_since(since).as_secs_f32() * 1000.0;
        if took > 0.0 {
            let pace = by.0.hypot(by.1) / took;
            pad.pace = Some(pad.pace.map_or(pace, |before| {
                before + (1.0 - (-took / EVENED).exp()) * (pace - before)
            }));
        }
        if pad.waits.is_some_and(|until| now < until) {
            return;
        }
        let gain = gain(pad.pace.unwrap_or(0.0)) * pad.speed * pad.scale;
        pad.left.0 += by.0 * gain;
        pad.left.1 += by.1 * gain;
        let whole = (pad.left.0.trunc(), pad.left.1.trunc());
        pad.left = (pad.left.0 - whole.0, pad.left.1 - whole.1);
        if whole != (0.0, 0.0) {
            said.push(mouse_relative(
                whole.0 as i32,
                whole.1 as i32,
                self.buttons,
                0,
            ));
        }
    }

    fn pad_lifted(&mut self, now: Instant, nth: usize, canceled: bool, said: &mut Vec<String>) {
        let many = self.down.len();
        let tapped = !canceled && !self.down.iter().any(|finger| finger.moved);
        let finger = self.down.remove(nth);
        let rested = now.duration_since(finger.since) >= LONG;
        match (many, self.pad.at) {
            (1, At::Moving) if tapped && rested => {
                self.press(now, MOUSE_BUTTON_SECONDARY, LONG_HELD, said);
            }
            (1, At::Moving) if tapped => self.press(now, MOUSE_BUTTON_PRIMARY, PAD_HELD, said),
            (1, At::Dragging) => {
                self.end_pad_drag(said);
                // A second tap, and not a drag: the second click of two.
                if tapped {
                    self.press(now, MOUSE_BUTTON_PRIMARY, TAP_HELD, said);
                }
            }
            (2, At::Several) if tapped => {
                self.press(now, MOUSE_BUTTON_SECONDARY, LONG_HELD, said);
                self.pad.at = At::Done;
            }
            (3, At::Several) if tapped => {
                self.press(now, MOUSE_BUTTON_MIDDLE, LONG_HELD, said);
                self.pad.at = At::Done;
            }
            _ => {}
        }
        self.pair = None;
        if self.down.len() < 2 {
            self.end_control(said);
        }
        match &mut self.down[..] {
            [left] => {
                left.moved = true;
                self.pad.at = At::Moving;
                (self.pad.last, self.pad.pace) = (Some((left.at, now)), None);
                self.pad.waits = Some(now + HAND_OVER);
            }
            // Two of three scroll on only where they land anew.
            [_, _, ..] => self.pad.at = At::Done,
            [] => {}
        }
    }

    fn pair_moved(
        &mut self,
        now: Instant,
        a: Point,
        b: Point,
        pixel: &impl Fn(Point) -> Option<Pixel>,
        said: &mut Vec<String>,
    ) {
        let Some(mut pair) = self.pair else {
            return;
        };
        let (middle, span) = (middle(a, b), distance(a, b));
        let kind = if let Some(kind) = pair.kind {
            kind
        } else {
            let (from_a, from_b) = pair.from;
            let (ways, began) = ((distance(from_a, a), distance(from_b, b)), pair.middle);
            let (across, down) = ((middle.0 - began.0).abs(), (middle.1 - began.1).abs());
            let (went, spread) = (across.hypot(down), (span - pair.span).abs());
            let (less, more) = (ways.0.min(ways.1), ways.0.max(ways.1));
            if went.max(spread) < SLOP || (less < more / 4.0 && more < ALONE) {
                return;
            }
            // The wheel turns what is under the pointer.
            self.end_drag(said);
            if let Some(to) = pixel(middle) {
                self.pointer = to;
                self.point(said);
            }
            if spread > went {
                Kind::Pinch
            } else {
                Kind::Scroll {
                    across: down < 2.0 * across,
                    down: across < 2.0 * down,
                }
            }
        };
        pair.kind = Some(kind);
        match kind {
            Kind::Pinch => {
                if pair.span > 0.0 && span > 0.0 {
                    pair.zoom += (span / pair.span).ln() / PINCH.ln();
                }
                let steps = notches(&mut pair.zoom, 1.0);
                self.zoom(steps, self.buttons, now, said);
            }
            Kind::Scroll { across, down } => {
                if down {
                    pair.left.1 += pair.middle.1 - middle.1;
                }
                if across {
                    pair.left.0 += pair.middle.0 - middle.0;
                }
                let down = notches(&mut pair.left.1, NOTCH);
                let right = notches(&mut pair.left.0, NOTCH);
                turn(self.buttons, down, right, said);
            }
        }
        (pair.middle, pair.span) = (middle, span);
        self.pair = Some(pair);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use FingerPhase::{Canceled, Landed, Lifted, Moved};

    /// A window at twice the points: a point is two pixels.
    struct Glass {
        fingers: Fingers,
        now: Instant,
    }

    impl Glass {
        fn new() -> Self {
            Self {
                fingers: Fingers::default(),
                now: Instant::now(),
            }
        }

        fn touch(&mut self, phase: FingerPhase, id: u64, x: f32, y: f32) -> Vec<String> {
            let pixel = |(x, y): Point| Some(((x * 2.0) as i32, (y * 2.0) as i32));
            self.fingers.take(self.now, phase, id, (x, y), pixel)
        }

        fn wait(&mut self, ms: u64) -> Vec<String> {
            self.now += Duration::from_millis(ms);
            self.fingers.tick(self.now)
        }
    }

    const NOTHING: [&str; 0] = [];

    #[test]
    fn a_tap_clicks_where_it_is() {
        let mut glass = Glass::new();
        assert_eq!(glass.touch(Landed, 7, 10.0, 20.0), NOTHING);
        assert_eq!(glass.wait(100), NOTHING);
        assert_eq!(glass.touch(Moved, 7, 14.0, 20.0), NOTHING, "it trembles");
        assert_eq!(glass.touch(Lifted, 7, 14.0, 20.0), ["m,28,40,1,0"]);
        assert_eq!(glass.wait(10), ["m,28,40,0,0"]);
        assert_eq!(glass.wait(1000), NOTHING);

        // The second tap of a double click ends the first one's.
        glass.touch(Landed, 8, 10.0, 20.0);
        glass.touch(Lifted, 8, 10.0, 20.0);
        assert_eq!(glass.touch(Landed, 9, 10.0, 20.0), ["m,20,40,0,0"]);
        assert_eq!(glass.touch(Lifted, 9, 10.0, 20.0), ["m,20,40,1,0"]);
    }

    #[test]
    fn a_drag_holds_the_button_from_where_the_finger_landed() {
        let mut glass = Glass::new();
        glass.touch(Landed, 1, 10.0, 10.0);
        assert_eq!(
            glass.touch(Moved, 1, 30.0, 10.0),
            ["m,20,20,1,0", "m,60,20,1,0"]
        );
        assert!(glass.fingers.drags());
        assert_eq!(glass.wait(2000), NOTHING, "it is no long press");
        assert_eq!(glass.touch(Moved, 1, 40.0, 11.0), ["m,80,22,1,0"]);
        assert_eq!(glass.touch(Lifted, 1, 41.0, 11.0), ["m,82,22,0,0"]);
        assert!(!glass.fingers.any());
    }

    #[test]
    fn a_finger_that_rests_is_a_right_click() {
        let mut glass = Glass::new();
        glass.touch(Landed, 1, 10.0, 10.0);
        glass.touch(Moved, 1, 12.0, 10.0);
        assert_eq!(glass.wait(740), NOTHING);
        assert_eq!(glass.wait(10), ["m,20,20,4,0"]);
        assert_eq!(glass.wait(50), ["m,20,20,0,0"]);
        assert_eq!(glass.touch(Moved, 1, 90.0, 10.0), NOTHING);
        assert_eq!(glass.touch(Lifted, 1, 90.0, 10.0), NOTHING);

        // One that lifts as the window was busy is told by its own time.
        glass.touch(Landed, 2, 10.0, 10.0);
        glass.now += Duration::from_millis(900);
        assert_eq!(glass.touch(Lifted, 2, 10.0, 10.0), ["m,20,20,4,0"]);
    }

    #[test]
    fn two_fingers_scroll_and_the_content_follows_them() {
        let mut glass = Glass::new();
        glass.touch(Landed, 1, 100.0, 200.0);
        assert_eq!(glass.touch(Landed, 2, 140.0, 200.0), NOTHING);
        glass.touch(Moved, 1, 100.0, 180.0);
        // Between them, once they are a scroll; and a notch for 50 points of the way.
        let moved = glass.touch(Moved, 2, 140.0, 180.0);
        assert_eq!(moved, ["m,240,360,0,0"]);
        assert_eq!(glass.touch(Moved, 1, 104.0, 140.0), NOTHING);
        assert_eq!(
            glass.touch(Moved, 2, 144.0, 140.0),
            ["m2,0,0,8,1", "m2,0,0,0,1"],
            "up is down, and a little aside is not"
        );
        glass.touch(Moved, 1, 104.0, 240.0);
        assert_eq!(
            glass.touch(Moved, 2, 144.0, 240.0).last().unwrap(),
            "m2,0,0,0,1"
        );
        assert_eq!(glass.touch(Lifted, 2, 144.0, 240.0), NOTHING);
        assert_eq!(glass.touch(Moved, 1, 10.0, 10.0), NOTHING, "left behind");
        assert_eq!(glass.touch(Lifted, 1, 10.0, 10.0), NOTHING);

        glass.touch(Landed, 1, 200.0, 10.0);
        glass.touch(Landed, 2, 200.0, 50.0);
        glass.touch(Moved, 1, 180.0, 10.0);
        glass.touch(Moved, 2, 180.0, 50.0);
        glass.touch(Moved, 1, 140.0, 10.0);
        let turned = glass.touch(Moved, 2, 140.0, 50.0);
        assert_eq!(turned, ["m2,0,0,128,1", "m2,0,0,0,1"], "left is right");
    }

    #[test]
    fn two_fingers_that_go_along_their_own_line_scroll() {
        let mut glass = Glass::new();
        glass.touch(Landed, 1, 200.0, 100.0);
        glass.touch(Landed, 2, 260.0, 100.0);
        let mut said = Vec::new();
        for step in 1..=10_u8 {
            let way = f32::from(step) * 12.0;
            said.extend(glass.touch(Moved, 1, 200.0 - way, 100.0));
            said.extend(glass.touch(Moved, 2, 260.0 - way, 100.0));
        }
        let turned = |verb: &&String| verb.starts_with("m2,0,0,128,");
        assert_eq!(said.iter().filter(turned).count(), 2, "{said:?}");
        assert!(!said.iter().any(|verb| verb.starts_with("kd")), "{said:?}");
    }

    #[test]
    fn a_pinch_is_the_wheel_with_control_held() {
        let mut glass = Glass::new();
        glass.touch(Landed, 1, 100.0, 100.0);
        glass.touch(Landed, 2, 200.0, 100.0);
        let apart = glass.touch(Moved, 2, 300.0, 100.0);
        assert_eq!(
            apart,
            ["m,400,200,0,0", "kd,65507,0", "m2,0,0,16,5", "m2,0,0,0,5"],
            "twice as far apart is five notches"
        );
        glass.now += Duration::from_millis(100);
        assert_eq!(
            glass.touch(Moved, 2, 250.0, 100.0),
            ["m2,0,0,8,1", "m2,0,0,0,1"]
        );
        assert_eq!(glass.wait(199), NOTHING);
        assert_eq!(glass.wait(1), ["ku,65507,0"]);
        glass.touch(Moved, 2, 200.0, 100.0);
        assert_eq!(glass.touch(Lifted, 2, 200.0, 100.0), ["ku,65507,0"]);
        assert_eq!(glass.touch(Lifted, 1, 100.0, 100.0), NOTHING);
    }

    #[test]
    fn a_touchpads_pinch_is_the_same_wheel() {
        let mut glass = Glass::new();
        let now = glass.now;
        // What a touchpad tells of are small steps: ten of these are a notch and a half.
        let mut said = Vec::new();
        for _ in 0..10 {
            said.extend(glass.fingers.pinch(1.02, 0, now));
        }
        assert_eq!(said, ["kd,65507,0", "m2,0,0,16,1", "m2,0,0,0,1"]);
        assert_eq!(
            glass.fingers.pinch(0.75, 1, now),
            ["m2,0,0,9,1", "m2,0,0,1,1"]
        );
        for nothing in [0.0, -1.0, f32::NAN, f32::INFINITY, 1.0] {
            assert_eq!(glass.fingers.pinch(nothing, 0, now), NOTHING);
        }
        assert_eq!(glass.wait(200), ["ku,65507,0"]);
    }

    #[test]
    fn a_drag_survives_a_finger_that_brushes_the_glass() {
        let mut glass = Glass::new();
        glass.touch(Landed, 1, 10.0, 10.0);
        glass.touch(Moved, 1, 50.0, 10.0);
        assert_eq!(glass.touch(Landed, 2, 90.0, 90.0), NOTHING);
        assert_eq!(glass.touch(Lifted, 2, 90.0, 90.0), NOTHING);
        assert_eq!(glass.touch(Moved, 1, 60.0, 10.0), ["m,120,20,1,0"]);

        // Two that become a scroll end it, and so does a third.
        glass.touch(Landed, 2, 90.0, 10.0);
        glass.touch(Moved, 1, 60.0, 40.0);
        assert_eq!(
            glass.touch(Moved, 2, 90.0, 40.0),
            NOTHING,
            "ended as the first of them went"
        );
        glass.touch(Lifted, 1, 60.0, 40.0);
        glass.touch(Lifted, 2, 90.0, 40.0);
        glass.touch(Landed, 1, 10.0, 10.0);
        glass.touch(Moved, 1, 50.0, 10.0);
        glass.touch(Landed, 2, 90.0, 10.0);
        assert_eq!(glass.touch(Landed, 3, 95.0, 10.0), ["m,100,20,0,0"]);
        for id in 1..=3 {
            assert_eq!(glass.touch(Lifted, id, 50.0, 10.0), NOTHING);
        }
    }

    #[test]
    fn a_finger_the_system_takes_clicks_nothing() {
        let mut glass = Glass::new();
        glass.touch(Landed, 1, 10.0, 10.0);
        assert_eq!(glass.touch(Canceled, 1, 0.0, 0.0), NOTHING);
        assert_eq!(glass.wait(1000), NOTHING);
        glass.touch(Landed, 1, 10.0, 10.0);
        glass.touch(Moved, 1, 50.0, 10.0);
        assert_eq!(
            glass.touch(Canceled, 1, 0.0, 0.0),
            ["m,100,20,0,0"],
            "let go of where it was last"
        );
        glass.touch(Landed, 1, 10.0, 10.0);
        glass.touch(Moved, 1, 50.0, 10.0);
        assert_eq!(glass.fingers.cancel(), ["m,100,20,0,0"]);
        assert_eq!(glass.touch(Moved, 1, 70.0, 10.0), NOTHING);
        assert_eq!(glass.touch(Lifted, 1, 70.0, 10.0), NOTHING);
    }

    #[test]
    fn on_a_touchscreen_each_finger_is_a_contact() {
        let mut glass = Glass::new();
        glass.touch(Landed, 1, 10.0, 10.0);
        glass.touch(Moved, 1, 50.0, 10.0);
        assert_eq!(glass.fingers.set_way(Way::Contacts), ["m,100,20,0,0"]);
        assert_eq!(glass.touch(Landed, 4, 1.0, 2.0), ["tc,0,4,2,4,1"]);
        assert_eq!(glass.touch(Landed, 5, 3.0, 4.0), ["tc,0,4,2,4,5,6,8,2"]);
        assert_eq!(glass.touch(Moved, 5, 3.0, 4.0), NOTHING, "where it was");
        assert_eq!(glass.touch(Moved, 5, 5.0, 4.0), ["tc,0,4,2,4,5,10,8,3"]);
        assert_eq!(glass.wait(499), NOTHING);
        assert_eq!(glass.wait(1), ["tc,0,4,2,4,5,10,8,4"], "said again");
        assert_eq!(glass.touch(Lifted, 4, 1.0, 2.0), ["tc,0,5,10,8,5"]);
        assert_eq!(glass.touch(Canceled, 5, 0.0, 0.0), ["tc,1,6"]);
        assert_eq!(glass.wait(5000), NOTHING);
        glass.touch(Landed, 6, 1.0, 1.0);
        assert_eq!(glass.fingers.set_way(Way::Direct), ["tc,1,8"]);
    }

    #[test]
    fn a_point_that_is_none_and_more_fingers_than_hands_have_are_let_be() {
        let mut glass = Glass::new();
        assert_eq!(glass.touch(Landed, 1, f32::NAN, 0.0), NOTHING);
        for id in 0..100 {
            glass.touch(Landed, id, 1.0, 1.0);
        }
        assert_eq!(glass.fingers.down.len(), MOST);
        let none = |_| None;
        let mut fingers = Fingers::default();
        let now = Instant::now();
        assert!(fingers.take(now, Landed, 1, (0.0, 0.0), none).is_empty());
        assert!(!fingers.any(), "beside the picture");
    }

    /// A trackpad on a picture with two pixels to a point.
    fn trackpad(speed: f32) -> Glass {
        let mut glass = Glass::new();
        glass.fingers.set_way(Way::Trackpad);
        glass.fingers.set_pad(speed, 2.0);
        glass
    }

    /// How far the pointer went in all.
    fn traveled(said: &[String]) -> (i32, i32) {
        let part = |verb: &String, nth| verb.split(',').nth(nth)?.parse::<i32>().ok();
        said.iter().fold((0, 0), |(x, y), verb| {
            (
                x + part(verb, 1).unwrap_or(0),
                y + part(verb, 2).unwrap_or(0),
            )
        })
    }

    #[test]
    fn a_trackpad_moves_the_pointer_by_what_the_finger_travels() {
        let slide = |speed, by: f32, ms| {
            let mut glass = trackpad(speed);
            assert_eq!(glass.touch(Landed, 1, 300.0, 300.0), NOTHING, "it stays");
            let mut said = Vec::new();
            for step in 1..=20_u8 {
                glass.wait(ms);
                said.extend(glass.touch(Moved, 1, 300.0 + f32::from(step) * by, 300.0));
            }
            assert_eq!(glass.touch(Lifted, 1, 300.0 + 20.0 * by, 300.0), NOTHING);
            traveled(&said)
        };
        // Twenty points slowly are forty pixels, at twice the speed eighty.
        assert_eq!(slide(1.0, 1.0, 10), (40, 0));
        assert_eq!(slide(2.0, 1.0, 10), (80, 0));
        // A flick goes three times as far, and no fraction of a pixel is lost.
        assert_eq!(slide(1.0, 20.0, 10), (2400, 0));
        assert_eq!(slide(0.25, 0.5, 10), (5, 0));
    }

    #[test]
    fn a_trackpad_taps_and_drags() {
        let mut glass = trackpad(1.0);
        glass.touch(Landed, 1, 10.0, 10.0);
        glass.wait(50);
        assert_eq!(glass.touch(Lifted, 1, 10.0, 10.0), ["m2,0,0,1,0"]);
        assert_eq!(glass.wait(179), NOTHING);
        assert_eq!(glass.wait(1), ["m2,0,0,0,0"]);

        // Two taps are two clicks.
        glass.touch(Landed, 1, 10.0, 10.0);
        glass.touch(Lifted, 1, 10.0, 10.0);
        glass.wait(100);
        assert_eq!(glass.touch(Landed, 2, 10.0, 10.0), NOTHING);
        assert_eq!(
            glass.touch(Lifted, 2, 10.0, 10.0),
            ["m2,0,0,0,0", "m2,0,0,1,0"]
        );
        assert_eq!(glass.wait(10), ["m2,0,0,0,0"]);

        // A tap and a finger that goes on is a drag.
        glass.touch(Landed, 1, 10.0, 10.0);
        glass.touch(Lifted, 1, 10.0, 10.0);
        glass.touch(Landed, 2, 10.0, 10.0);
        glass.wait(400);
        assert_eq!(glass.touch(Moved, 2, 30.0, 10.0), ["m2,40,0,1,0"]);
        assert_eq!(glass.touch(Lifted, 2, 30.0, 10.0), ["m2,0,0,0,0"]);
        assert_eq!(glass.wait(1000), NOTHING);
    }

    #[test]
    fn a_trackpad_has_two_more_buttons_and_a_wheel() {
        let mut glass = trackpad(1.0);
        // A finger that rested clicks as it lifts, and may move the pointer instead.
        glass.touch(Landed, 1, 10.0, 10.0);
        assert_eq!(glass.wait(800), NOTHING);
        assert_eq!(glass.touch(Lifted, 1, 10.0, 10.0), ["m2,0,0,4,0"]);
        assert_eq!(glass.wait(50), ["m2,0,0,0,0"]);

        for (fingers, button) in [(2, 4), (3, 2)] {
            for id in 1..=fingers {
                assert_eq!(glass.touch(Landed, id, 10.0 * id as f32, 10.0), NOTHING);
            }
            let clicked = [format!("m2,0,0,{button},0")];
            assert_eq!(glass.touch(Lifted, 1, 10.0, 10.0), clicked);
            assert_eq!(glass.wait(50), ["m2,0,0,0,0"]);
            for id in 2..=fingers {
                let at = 10.0 * id as f32;
                assert_eq!(glass.touch(Lifted, id, at, 10.0), NOTHING, "once");
            }
        }

        glass.touch(Landed, 1, 100.0, 200.0);
        glass.touch(Landed, 2, 140.0, 200.0);
        glass.touch(Moved, 1, 100.0, 180.0);
        assert_eq!(glass.touch(Moved, 2, 140.0, 180.0), NOTHING);
        glass.touch(Moved, 1, 100.0, 140.0);
        assert_eq!(
            glass.touch(Moved, 2, 140.0, 140.0),
            ["m2,0,0,8,1", "m2,0,0,0,1"]
        );
        // The last of them rolls away, and moves the pointer only where it stays.
        assert_eq!(glass.touch(Lifted, 2, 140.0, 140.0), NOTHING);
        assert_eq!(glass.touch(Moved, 1, 110.0, 140.0), NOTHING);
        glass.wait(200);
        assert_eq!(glass.touch(Moved, 1, 112.0, 140.0), ["m2,4,0,0,0"]);
        assert_eq!(glass.touch(Lifted, 1, 112.0, 140.0), NOTHING);
    }

    #[test]
    fn one_finger_scrolls_where_the_user_has_it_so() {
        let mut glass = Glass::new();
        glass.fingers.set_way(Way::Scroll);
        glass.touch(Landed, 1, 100.0, 200.0);
        assert_eq!(glass.touch(Moved, 1, 100.0, 180.0), ["m,200,400,0,0"]);
        assert_eq!(
            glass.touch(Moved, 1, 103.0, 140.0),
            ["m2,0,0,8,1", "m2,0,0,0,1"]
        );
        assert_eq!(glass.touch(Lifted, 1, 103.0, 140.0), NOTHING, "no click");
        glass.touch(Landed, 1, 10.0, 10.0);
        assert_eq!(glass.touch(Lifted, 1, 10.0, 10.0), ["m,20,20,1,0"]);
    }
}
