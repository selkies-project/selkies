/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The turns of an X server's screen, for a window that nothing keeps whole.
//!
//! Where a compositor runs, it shows whole pictures. Without one, a picture that is drawn while the
//! screen is being read shows as two halves. So each frame is for one of the screen's turns, and shown
//! with it.
//!
//! A picture is drawn as it comes, for the next turn that has none: whatever holds the frame up then
//! has the rest of the turn to pass. One that comes close before a turn that has its frame is begun
//! right after that, and so are those after it: pictures that come now before a turn and now after
//! it would be seen to jerk. Where pictures come faster than the screen has turns, and for
//! the interface, a frame is begun just before the turn instead, from the newest there is by then.
//!
//! What is left before a turn is enough for a slow frame. A picture that comes within it is drawn at
//! once all the same where the server tells which turn each frame had: most are in time
//! ([`Plan::edge`]). And where it tells of one that was late, those behind it are not left to be as late
//! from there on ([`Plan::shown`]).
//!
//! The turns are heard over a connection of its own, which the window's thread knows nothing of, and
//! asked for on a window of its own ([`Asker`]): an answer goes to everyone who listens to the window
//! it was asked on, and a driver that listens to the one it draws on may take it for its own frame's.
//! Nothing waits to hear of one: they are reckoned from the last that was heard.
//!
//! A screen that only exists in memory is read by nobody line by line, and has no turns to wait for.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use rustix::time::{ClockId, clock_gettime};
use winit::raw_window_handle::{HasWindowHandle as _, RawWindowHandle};
use winit::window::Window;
use x11rb::connection::Connection as _;
use x11rb::protocol::Event;
use x11rb::protocol::present::{CompleteKind, CompleteMode, ConnectionExt as _, EventMask};
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::xproto::{
    ConfigureWindowAux, ConnectionExt as _, CreateWindowAux, WindowClass,
};
use x11rb::rust_connection::RustConnection;

use crate::canvas::Due;
use crate::gpu::waits_for_screen;

/// How often it is looked whether a compositor runs.
const LOOK: Duration = Duration::from_secs(1);
/// What is left between the end of the drawing and the turn, beside the time it took lately.
const SPARE: u64 = 2_000;
/// How long the turns are reckoned from the last that was heard.
const STALE: u64 = 10_000_000;
/// How long an answer may take, and all that are needed to begin.
const LOST: u64 = 500_000;
const MEETING: Duration = Duration::from_millis(200);
/// How long a turn is taken to be while nobody knows.
const QUICK: f64 = 8_000.0;
/// The mark of a question for a turn, beside that for where the screen is.
const TURN: u32 = 1;
/// How far off a turn may be heard before the screen counts as another.
const OFF: u64 = 2_000;
/// How close to a turn a frame is still tried for it: at first, and at the least.
const EDGE: u64 = 1_000;
const EDGE_LEAST: u64 = 300;
/// How long after a turn its frame is on the screen for sure.
const SHOWN: u64 = 500;
/// The most frames that are waited for to be shown. Drivers hold fewer.
const LINE: usize = 8;
/// What a picture weighs that comes when the next turn has one, against one that has its own turn;
/// from which sum on pictures are held to come faster than the turns; and the most it can be.
const CROWD: u32 = 4;
const CROWDED: u32 = 8;
const CROWD_MOST: u32 = 32;

/// When the screen has its turns, in microseconds of the clock that X servers tell them by.
#[derive(Debug, Default)]
struct Turns {
    /// The first turn that was heard of this screen, and the last: when, and its number.
    first: Option<(u64, u64)>,
    last: (u64, u64),
    /// The turn the last frame was for.
    taken: u64,
}

impl Turns {
    fn heard(&mut self, at: u64, number: u64) {
        // One that went back, or whose turn comes at another time than reckoned, is another screen.
        let goes_on = self.first.is_some() && number >= self.last.1;
        let due = self.at(number);
        if !goes_on || due.is_some_and(|due| due.abs_diff(at) > OFF) {
            self.first = Some((at, number));
            self.taken = 0;
        }
        self.last = (at, number);
    }

    /// The time from one turn to the next, once two were heard.
    fn length(&self) -> Option<f64> {
        let (at, number) = self.first?;
        let turns = self.last.1.checked_sub(number).filter(|turns| *turns > 0)?;
        let took = self.last.0.checked_sub(at)?;
        Some(took as f64 / turns as f64).filter(|length| (1_000.0..200_000.0).contains(length))
    }

    /// When turn `number` is, which is not before the last one heard.
    fn at(&self, number: u64) -> Option<u64> {
        let after = number.checked_sub(self.last.1)?;
        Some(self.last.0 + (after as f64 * self.length()?) as u64)
    }

    /// The number of the turn that was at `at`. A window's turns are counted from where it has been, so
    /// that another's numbers say nothing here.
    fn number_at(&self, at: u64) -> Option<u64> {
        let turns = (at as f64 - self.last.0 as f64) / self.length()?;
        self.last.1.checked_add_signed(turns.round() as i64)
    }

    /// The first turn after `now`, whether it has a frame or not: when, and its number.
    fn coming(&self, now: u64) -> Option<(u64, u64)> {
        let since = now.saturating_sub(self.last.0);
        if since > STALE {
            return None;
        }
        let turns = (since as f64 / self.length()?) as u64 + 1;
        let number = self.last.1 + turns;
        Some((self.at(number)?.max(now), number))
    }

    /// The next turn a frame can be for that is ready `cost` after `now`: when, and its number. Each
    /// has one frame.
    fn next(&self, now: u64, cost: u64) -> Option<(u64, u64)> {
        let since = (now + cost).saturating_sub(self.last.0);
        if since > STALE {
            return None;
        }
        let turns = (since as f64 / self.length()?).ceil() as u64;
        let number = (self.last.1 + turns.max(1)).max(self.taken + 1);
        // Another screen's numbers may lie anywhere.
        let number = number.min(self.last.1 + turns + 2);
        Some((self.at(number)?, number))
    }
}

/// A frame that is on its way to the screen: the turn it is for, and how long before that it was begun
/// where it was tried close to it ([`Plan::edge`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Frame {
    due: u64,
    tried: Option<u64>,
}

/// When frames are begun, by the turns and how the last ones went.
#[derive(Debug, Default)]
struct Plan {
    turns: Turns,
    /// How close to a turn a frame may begin and be shown with it, as those before it were or not, in
    /// microseconds. None is tried before the server told of a frame.
    edge: Option<u64>,
    /// The frame that is being drawn, and those that were and are not shown, the oldest first, each with
    /// its number.
    drawing: Option<Frame>,
    line: VecDeque<(u32, Frame)>,
    /// How many frames were handed over, planned or not, and the serial the server told of the first
    /// with. Drivers count one up with each.
    handed: u32,
    first: Option<u32>,
    /// How long the drawing took lately, in microseconds.
    cost: u64,
    /// How often pictures shared a turn lately ([`CROWD`]).
    crowd: u32,
}

impl Plan {
    /// When to begin the frame that is due at `now`, which has its turn then. None is known where the
    /// turns are not.
    fn begin(&mut self, now: u64, due: Due) -> Option<u64> {
        self.drawing = None;
        if due.was_crowded {
            self.crowd += CROWD;
        }
        let slow = self.cost + SPARE;
        let (turn, number) = self.turns.coming(now)?;
        let left = turn - now;
        let is_free = self.turns.taken < number;
        if is_free && left < slow && self.edge.is_some_and(|edge| left >= edge) {
            self.drawing = Some(Frame {
                due: number,
                tried: Some(left),
            });
            self.turns.taken = number;
            return Some(now);
        }
        // Only one frame is under way, which another would take the place of.
        let begin = if left < slow {
            turn + SHOWN
        } else if is_free {
            now
        } else {
            u64::MAX
        };
        let (turn, number) = self.turns.next(now, slow)?;
        self.drawing = Some(Frame {
            due: number,
            tried: None,
        });
        self.turns.taken = number;
        if due.is_picture {
            self.crowd = if begin == u64::MAX {
                self.crowd + CROWD
            } else {
                self.crowd.saturating_sub(1)
            };
        }
        self.crowd = self.crowd.min(CROWD_MOST);
        let late = (turn - slow).max(now);
        let is_early = due.is_picture && self.crowd < CROWDED;
        Some(if is_early { begin.min(late) } else { late })
    }

    /// A frame is handed over, the one that was begun last if it is `planned`.
    fn drawn(&mut self, planned: bool) {
        if let Some(frame) = self.drawing.take().filter(|_| planned) {
            self.line.push_back((self.handed, frame));
        }
        self.handed = self.handed.wrapping_add(1);
        if self.line.len() > LINE {
            // Nothing is told of them.
            self.line.clear();
        }
    }

    /// Hears of a turn.
    fn heard(&mut self, at: u64, number: u64) {
        self.turns.heard(at, number);
        if self.turns.taken == 0 {
            // They are for another screen's.
            self.line.clear();
        }
    }

    /// Hears that the frame with `serial` was shown, with turn `seen` where that is known. Without one it
    /// came to its end unseen, or is of the first, before the turns were heard.
    ///
    /// One that is late takes the turn of the next in line, and that one the turn after it, for as long
    /// as each picture finds the one before it still waiting. So those in line count as shown one after
    /// the other from there on, and the next to be begun is for a turn that has none: a turn passes
    /// without a new frame, and the line is gone.
    fn shown(&mut self, serial: u32, seen: Option<u64>) {
        let told = serial.wrapping_sub(*self.first.get_or_insert(serial));
        let edge = self.edge.get_or_insert(EDGE);
        // Of one before it nothing is told any more.
        let is_past = |handed: u32| handed != told && told.wrapping_sub(handed) < u32::MAX / 2;
        while self
            .line
            .front()
            .is_some_and(|(handed, _)| is_past(*handed))
        {
            self.line.pop_front();
        }
        if self.line.front().is_none_or(|(handed, _)| *handed != told) {
            return;
        }
        let Some(((_, frame), number)) = self.line.pop_front().zip(seen) else {
            return;
        };
        if number <= frame.due {
            if frame.tried.is_some() {
                *edge -= (*edge - EDGE_LEAST) / 8;
            }
            return;
        }
        if let Some(left) = frame.tried {
            // Not further than what a slow frame has.
            *edge = (left + EDGE_LEAST).min(SPARE).max(*edge);
        }
        let mut taken = number;
        for (_, next) in &mut self.line {
            taken += 1;
            next.due = taken;
        }
        self.turns.taken = self.turns.taken.max(taken);
    }
}

/// The window turns are asked for on: one inside the drawn one, never seen and of its size, so that it
/// is on the same screen. It goes with the connection, or with the window it is in.
struct Asker {
    id: u32,
    size: (u16, u16),
}

impl Asker {
    fn inside(to: &RustConnection, window: u32) -> Result<Self, Box<dyn std::error::Error>> {
        let around = to.get_geometry(window)?.reply()?;
        let (id, size) = (to.generate_id()?, (around.width, around.height));
        to.create_window(
            0,
            id,
            window,
            0,
            0,
            size.0,
            size.1,
            0,
            WindowClass::INPUT_ONLY,
            x11rb::COPY_FROM_PARENT,
            &CreateWindowAux::new(),
        )?
        .check()?;
        let events = to.generate_id()?;
        to.present_select_input(events, id, EventMask::COMPLETE_NOTIFY)?
            .check()?;
        Ok(Self { id, size })
    }

    /// Follows the size of `window`, which it is in.
    fn follow(
        &mut self,
        to: &RustConnection,
        window: u32,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let around = to.get_geometry(window)?.reply()?;
        let size = (around.width, around.height);
        if self.size != size {
            self.size = size;
            let size = ConfigureWindowAux::new()
                .width(u32::from(size.0))
                .height(u32::from(size.1));
            to.configure_window(self.id, &size)?;
        }
        Ok(())
    }
}

/// The screen a window is on.
pub struct Screen {
    to: RustConnection,
    window: u32,
    asker: Asker,
    /// Who holds this shows whole pictures.
    compositor: u32,
    looked: Option<Instant>,
    is_bare: bool,
    plan: Plan,
    /// When a turn was asked for last.
    asked: Option<u64>,
    /// When the drawing began.
    begun: Option<u64>,
}

/// Whether nothing reads the screen line by line: no monitor's mode has a clock.
fn is_in_memory(to: &RustConnection, screen: usize) -> Result<bool, Box<dyn std::error::Error>> {
    let root = to.setup().roots[screen].root;
    if !to.query_extension(b"RANDR")?.reply()?.present {
        return Ok(false);
    }
    to.randr_query_version(1, 3)?.reply()?;
    let all = to.randr_get_screen_resources_current(root)?.reply()?;
    let mut shown = 0;
    for crtc in &all.crtcs {
        let mode = to.randr_get_crtc_info(*crtc, all.config_timestamp)?;
        let mode = mode.reply()?.mode;
        if let Some(mode) = all.modes.iter().find(|known| known.id == mode) {
            if mode.dot_clock != 0 {
                return Ok(false);
            }
            shown += 1;
        }
    }
    Ok(shown > 0)
}

fn now() -> u64 {
    let now = clock_gettime(ClockId::Monotonic);
    let seconds = u64::try_from(now.tv_sec).unwrap_or(0);
    seconds * 1_000_000 + u64::try_from(now.tv_nsec).unwrap_or(0) / 1_000
}

impl Screen {
    /// The screen of `window`, where that is one of an X server that tells its turns.
    pub fn of(window: &Window) -> Option<Self> {
        let window = match window.window_handle().ok()?.as_raw() {
            RawWindowHandle::Xlib(handle) => u32::try_from(handle.window).ok()?,
            RawWindowHandle::Xcb(handle) => handle.window.get(),
            _ => return None,
        };
        Self::meet(None, window, waits_for_screen() == Some(true))
            .inspect_err(|why| log::info!(target: "desktop", "the screen's turns: {why}"))
            .ok()
            .flatten()
    }

    /// `any` is whether a screen that only exists in memory counts too.
    fn meet(
        server: Option<&str>,
        window: u32,
        any: bool,
    ) -> Result<Option<Self>, Box<dyn std::error::Error>> {
        let (to, screen) = x11rb::connect(server)?;
        // Behind it is a compositor of Wayland, which shows whole pictures.
        if to.query_extension(b"XWAYLAND")?.reply()?.present {
            return Ok(None);
        }
        if !any && is_in_memory(&to, screen)? {
            return Ok(None);
        }
        to.present_query_version(1, 0)?.reply()?;
        let name = format!("_NET_WM_CM_S{screen}");
        let compositor = to.intern_atom(false, name.as_bytes())?.reply()?.atom;
        // When its frames are shown.
        let events = to.generate_id()?;
        to.present_select_input(events, window, EventMask::COMPLETE_NOTIFY)?
            .check()?;
        let asker = Asker::inside(&to, window)?;
        let mut screen = Self {
            to,
            window,
            asker,
            compositor,
            looked: None,
            is_bare: false,
            plan: Plan::default(),
            asked: None,
            begun: None,
        };
        // The first few are waited for, before there is anything to draw.
        let until = Instant::now() + MEETING;
        while screen.plan.turns.length().is_none() && Instant::now() < until {
            screen.hear();
            std::thread::sleep(Duration::from_millis(1));
        }
        Ok(Some(screen))
    }

    /// Asks for a turn by its number, or with none for where the screen is.
    fn ask(&mut self, number: Option<u64>) {
        let serial = u32::from(number.is_some());
        let number = number.unwrap_or(0);
        let sent = self
            .to
            .present_notify_msc(self.asker.id, serial, number, 0, 0)
            .map(|_| ());
        let _ = sent.and_then(|()| self.to.flush());
        self.asked = Some(now());
    }

    /// Takes in what the server told. Returns the last turn it told of, when it was and its number.
    fn take_in(&mut self) -> Option<(u64, u64)> {
        let mut told = None;
        while let Ok(Some(event)) = self.to.poll_for_event() {
            if let Event::PresentCompleteNotify(turn) = event {
                if turn.kind == CompleteKind::PIXMAP {
                    let number = self.plan.turns.number_at(turn.ust);
                    let seen = number.filter(|_| turn.mode != CompleteMode::SKIP);
                    self.plan.shown(turn.serial, seen);
                    continue;
                }
                if turn.serial == TURN {
                    self.plan.heard(turn.ust, turn.msc);
                }
                told = Some((turn.ust, turn.msc));
            }
        }
        told
    }

    /// Takes in what the server told, and asks for a turn that is still to come: of one that has gone
    /// by not every server says when it was.
    fn hear(&mut self) {
        if let Some((at, number)) = self.take_in() {
            let since = now().saturating_sub(at) as f64;
            let gone = since / self.plan.turns.length().unwrap_or(QUICK);
            self.ask(Some(number + gone as u64 + 2));
        } else if self.asked.is_none_or(|asked| now() - asked > LOST) {
            // The window may have gone to a screen that counts otherwise.
            self.ask(None);
        }
    }

    /// Whether nothing but the screen itself keeps the window's pictures whole.
    pub fn is_bare(&mut self) -> bool {
        let at = Instant::now();
        if self.looked.is_none_or(|looked| at - looked >= LOOK) {
            self.looked = Some(at);
            let _ = self.asker.follow(&self.to, self.window);
            let owner = self.to.get_selection_owner(self.compositor);
            let owner = owner.ok().and_then(|asked| asked.reply().ok());
            self.is_bare = owner.is_some_and(|answer| answer.owner == x11rb::NONE);
        }
        self.is_bare
    }

    /// Sleeps until the frame that is `due` is to be begun.
    pub fn sleep_before(&mut self, due: Due) {
        self.hear();
        let from = now();
        if let Some(begin) = self.plan.begin(from, due) {
            std::thread::sleep(Duration::from_micros(begin - from));
        }
        self.begun = Some(now());
    }

    /// The frame is drawn. `whole` is whether it was for one of the turns.
    pub fn drawn(&mut self, whole: bool) {
        self.plan.drawn(whole);
        if !whole {
            // It tells of these frames as well, which would pile up.
            self.take_in();
            return;
        }
        if let Some(begun) = self.begun.take() {
            // The longest of late, but no more than leaves the pictures new.
            let took = now().saturating_sub(begun).min(8_000);
            self.plan.cost = took.max(self.plan.cost - self.plan.cost / 16);
        }
        self.hear();
    }

    /// Sleeps until the next turn.
    pub fn sleep_until(&mut self) {
        self.hear();
        let from = now();
        if let Some((turn, number)) = self.plan.turns.next(from, 0) {
            self.plan.turns.taken = number;
            std::thread::sleep(Duration::from_micros(turn.saturating_sub(from)));
        }
        self.hear();
    }
}

#[cfg(test)]
mod tests {
    use x11rb::wrapper::ConnectionExt as _;

    use super::*;

    /// Those of a screen with 60 a second, from number 1000 at 5 s on.
    fn turns() -> Turns {
        let mut turns = Turns::default();
        assert_eq!(turns.next(5_000_000, 0), None, "nothing was heard");
        turns.heard(5_000_000, 1_000);
        assert_eq!(
            turns.next(5_000_000, 0),
            None,
            "one says nothing of the next"
        );
        turns.heard(6_000_000, 1_060);
        turns
    }

    #[test]
    fn a_frame_is_for_the_next_turn_it_can_be_ready_for() {
        let mut turns = turns();
        let (at, number) = turns.next(6_001_000, 3_000).expect("a turn");
        assert_eq!((at, number), (6_016_666, 1_061));
        // That one is as good as here.
        assert_eq!(turns.next(6_015_000, 3_000), Some((6_033_333, 1_062)));
        // Long after the last that was heard, it is still right.
        assert_eq!(turns.next(8_001_000, 0), Some((8_016_666, 1_181)));
        assert_eq!(turns.next(17_000_000, 0), None, "too long");

        turns.taken = number;
        assert_eq!(turns.next(6_002_000, 3_000), Some((6_033_333, 1_062)));
    }

    #[test]
    fn a_frame_is_tried_as_late_as_those_before_were_in_time() {
        let mut plan = Plan::default();
        // The driver's serials begin somewhere.
        let shown = |plan: &mut Plan, due, tried, turn| {
            plan.drawing = Some(Frame { due, tried });
            plan.drawn(true);
            plan.shown(40 + plan.handed, Some(turn));
        };
        shown(&mut plan, 7, None, 7);
        assert_eq!(plan.edge, Some(EDGE), "the server tells");
        for turn in 8..60 {
            shown(&mut plan, turn, Some(1_200), turn);
        }
        assert!(plan.edge.is_some_and(|edge| edge < EDGE_LEAST + 10));

        shown(&mut plan, 60, Some(500), 61);
        assert_eq!(plan.turns.taken, 61, "too late, and in another's place");
        assert_eq!(plan.edge, Some(500 + EDGE_LEAST));
        shown(&mut plan, 70, None, 71);
        assert_eq!(plan.edge, Some(500 + EDGE_LEAST), "that one was not tried");
        assert!(plan.line.is_empty());
    }

    #[test]
    fn a_frame_that_is_early_or_not_planned_is_not_taken_for_the_next() {
        let mut plan = Plan::default();
        let hand = |plan: &mut Plan, due: Option<u64>| {
            let was = Frame {
                due: 1,
                tried: None,
            };
            plan.drawing = Some(due.map_or(was, |due| Frame { due, tried: None }));
            plan.drawn(due.is_some());
        };
        for due in [Some(5), None, Some(7), Some(8)] {
            hand(&mut plan, due);
        }
        plan.turns.taken = 8;
        // The first is a turn early, the second was for none, and the third is in time.
        for (serial, turn) in [(90, 4), (91, 6), (92, 7)] {
            plan.shown(serial, Some(turn));
        }
        assert_eq!((plan.turns.taken, plan.line.len()), (8, 1));
        plan.shown(93, Some(8));
        assert_eq!((plan.turns.taken, plan.line.len()), (8, 0));
        // One shown before the turns are known counts as well.
        let mut begun = Plan::default();
        hand(&mut begun, None);
        begun.shown(5, None);
        hand(&mut begun, Some(3));
        begun.shown(6, Some(4));
        assert_eq!(begun.turns.taken, 4, "that one was late");
        // One that nothing was told of leaves nothing behind either.
        hand(&mut plan, Some(9));
        hand(&mut plan, Some(10));
        plan.shown(95, Some(10));
        assert!(plan.line.is_empty());
    }

    /// Pictures that come once a turn to a driver that shows one frame a turn, in the order they were
    /// drawn in. One that is late once made all that followed as late.
    #[test]
    fn a_late_frame_does_not_leave_a_line_behind_it() {
        let mut plan = plan();
        let mut waiting = VecDeque::new();
        let (mut picture, mut from, mut late) = (5.0, 0.0_f64, Vec::new());
        for turn in 1_061..1_100_u64 {
            let ends = f64::from(u32::try_from(turn - 1_060).unwrap()) * 16.667;
            // What is drawn before this turn; a picture that comes meanwhile is in the frame.
            while picture < ends - 0.5 {
                let at = picture.max(from);
                if at >= ends - 0.5 {
                    break;
                }
                let begun = begins(&mut plan, PICTURE, &[at])[0].0;
                while picture <= begun {
                    picture += 16.667;
                }
                from = begun;
                plan.drawn(true);
                let (serial, frame) = plan.line.back().expect("one is drawn");
                waiting.push_back((*serial, frame.due));
            }
            // The driver has a bad moment, and shows none.
            if turn == 1_065 {
                continue;
            }
            if let Some((serial, due)) = waiting.pop_front() {
                plan.shown(serial, Some(turn));
                late.push(turn - due.min(turn));
            }
        }
        assert!(late.contains(&1), "{late:?}");
        assert!(
            late[late.len() - 20..].iter().all(|late| *late == 0),
            "{late:?}"
        );
    }

    /// A plan by the turns of [`turns`], and when it begins frames that are due at `at` ms of the
    /// first turn's end and on, each with its turn's number.
    fn begins(plan: &mut Plan, due: Due, at: &[f64]) -> Vec<(f64, u64)> {
        let when = |ms: f64| 6_000_000 + (ms * 1_000.0) as u64;
        let begun = at.iter().map(|at| {
            let begin = plan.begin(when(*at), due).expect("the turns are known");
            ((begin - 6_000_000) as f64 / 1_000.0, plan.turns.taken)
        });
        begun.collect()
    }

    const PICTURE: Due = Due {
        at_once: false,
        is_picture: true,
        was_crowded: false,
    };

    fn plan() -> Plan {
        Plan {
            turns: turns(),
            cost: 1_000,
            ..Plan::default()
        }
    }

    #[test]
    fn a_picture_with_a_turn_of_its_own_is_drawn_as_it_comes() {
        let mut plan = plan();
        let begun = begins(&mut plan, PICTURE, &[5.0, 21.0, 38.0]);
        assert_eq!(begun, [(5.0, 1_061), (21.0, 1_062), (38.0, 1_063)]);
        // Another one before that turn waits for the newest there is before the next.
        assert_eq!(
            begins(&mut plan, PICTURE, &[45.0]),
            [(63.666, 1_064)],
            "3 ms before it"
        );
        assert_eq!(begins(&mut plan, PICTURE, &[70.0]), [(70.0, 1_065)]);
        // Close before a turn with a frame, one is begun after that, and those that follow too.
        let begun = begins(&mut plan, PICTURE, &[82.0, 98.0, 115.5]);
        assert_eq!(begun, [(83.833, 1_066), (100.5, 1_067), (117.166, 1_068)]);
    }

    #[test]
    fn the_interface_waits_for_what_else_comes() {
        let mut plan = plan();
        let interface = Due {
            is_picture: false,
            ..PICTURE
        };
        assert_eq!(begins(&mut plan, interface, &[5.0]), [(13.666, 1_061)]);
    }

    #[test]
    fn a_stream_faster_than_the_screen_is_shown_by_its_newest_pictures() {
        let mut plan = plan();
        let mut at = 1.0;
        let mut early = 0;
        // Two pictures a turn, of which those that come while a frame waits are in it.
        for _ in 0..120 {
            let from = at;
            let due = Due {
                was_crowded: early == 0,
                ..PICTURE
            };
            let (begin, _) = begins(&mut plan, due, &[from])[0];
            early = u32::from(begin <= from);
            while at <= begin {
                at += 8.333;
            }
            if at > 200.0 {
                assert_eq!(early, 0, "at {from} ms");
            }
        }
        // One with a turn for each is drawn as it comes again, half a second later at most.
        let begun = (0..40).map(|n| at + 16.667 * f64::from(n));
        let begun: Vec<f64> = begun.collect();
        let begins = begins(&mut plan, PICTURE, &begun);
        assert!((begins[39].0 - begun[39]).abs() < 0.01, "{begins:?}");
    }

    #[test]
    fn another_screen_is_learnt_anew() {
        let mut turns = turns();
        turns.taken = 1_062;
        // One with 144 a second, which counts from elsewhere.
        turns.heard(6_100_000, 77);
        assert_eq!(turns.next(6_100_000, 0), None);
        turns.heard(6_800_000, 77 + 101);
        let (at, number) = turns.next(6_801_000, 0).expect("a turn");
        assert_eq!(number, 77 + 102);
        assert!(at.abs_diff(6_806_931) <= 1, "{at}");
    }

    #[test]
    fn a_frame_of_another_window_s_count_is_known_by_its_time() {
        let turns = turns();
        assert_eq!(turns.number_at(6_000_000), Some(1_060));
        assert_eq!(turns.number_at(5_983_400), Some(1_059));
        assert_eq!(turns.number_at(6_050_100), Some(1_063));
        assert_eq!(Turns::default().number_at(6_000_000), None);
    }

    /// A driver that draws to a window hears all that is told of it, and one took the turns for its own
    /// frames: each then waited for as many turns as there had been frames.
    #[test]
    fn nobody_who_draws_to_the_window_hears_of_the_turns() {
        let Some(server) = crate::x11_server::Server::start() else {
            return;
        };
        let (driver, screen) = x11rb::connect(Some(&server.name)).unwrap();
        let root = driver.setup().roots[screen].root;
        let window = driver.generate_id().unwrap();
        let how = CreateWindowAux::new();
        let kind = WindowClass::INPUT_OUTPUT;
        let made = driver.create_window(0, window, root, 0, 0, 64, 48, 0, kind, 0, &how);
        made.unwrap().check().unwrap();
        driver.map_window(window).unwrap();
        driver.present_query_version(1, 0).unwrap().reply().unwrap();
        let events = driver.generate_id().unwrap();
        let asks = driver.present_select_input(events, window, EventMask::COMPLETE_NOTIFY);
        asks.unwrap().check().unwrap();

        let of_window = Screen::meet(Some(&server.name), window, true).unwrap();
        let mut screen = of_window.expect("a server with turns");
        assert!(screen.plan.turns.length().is_some(), "the turns are heard");
        let size = ConfigureWindowAux::new().width(320).height(200);
        driver.configure_window(window, &size).unwrap();
        driver.sync().unwrap();
        assert!(screen.is_bare(), "no compositor runs");
        assert_eq!(screen.asker.size, (320, 200));
        screen.sleep_until();
        assert!(screen.plan.turns.last.1 > 0);

        driver.sync().unwrap();
        assert!(driver.poll_for_event().unwrap().is_none());
    }

    #[test]
    fn a_turn_that_is_told_twice_or_late_changes_nothing() {
        let mut turns = turns();
        turns.heard(6_000_000, 1_060);
        assert_eq!(turns.next(6_001_000, 0), Some((6_016_666, 1_061)));
    }
}
