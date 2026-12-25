/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The pages' fingers on a touchscreen the host takes contacts from ([`TouchPanel`]), which
//! Windows makes for a program that asks (`windows_pointer`).
//!
//! A page says which of its fingers are down and where, all of them each time, so a message lost
//! or overtaken costs nothing the next one does not say. Windows takes one frame of every contact
//! there is, each with what changed, so [`Fingers`] keeps how they were and gives the frame
//! between; every page's fingers are contacts of the one screen.
//!
//! Windows ends a contact it has not heard of for a while, so the frame is said again while a
//! finger is down ([`Fingers::due`]). A page does the same for the server: one that stopped, its
//! link gone or its messages no longer admitted, has its fingers taken away after
//! [`PAGE_STALE`]. Fingers taken away rather than lifted are canceled, which clicks nothing.
//!
//! A contact the host lost stays lost: its finger, still on the page's glass, would otherwise press
//! wherever it is by then, on whatever desktop has the input. It counts again once it has lifted.
//!
//! Where only the pointer's events get through ([`XLink::pointer_only`]), the first finger down is
//! the pointer and its left button. Nothing here calls Windows, so it is tested on every platform.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use log::warn;

use super::x11_link::XLink;

/// Windows' pointer flags, a pen's too.
pub mod pointer {
    pub const NEW: u32 = 0x0000_0001;
    pub const INRANGE: u32 = 0x0000_0002;
    pub const INCONTACT: u32 = 0x0000_0004;
    pub const FIRSTBUTTON: u32 = 0x0000_0010;
    pub const SECONDBUTTON: u32 = 0x0000_0020;
    pub const CANCELED: u32 = 0x0000_8000;
    pub const DOWN: u32 = 0x0001_0000;
    pub const UPDATE: u32 = 0x0002_0000;
    pub const UP: u32 = 0x0004_0000;
}

/// The contacts a screen has at once, every page's together: two hands'.
pub const CONTACTS: usize = 10;
/// The most fingers kept as lost, those of pages that never came back among them.
const MOST_LOST: usize = 64;
/// How often a frame is said again while a finger is down.
const KEEP_ALIVE: Duration = Duration::from_millis(50);
/// How long a page's fingers stay down with nothing from it. The page says them every 500 ms
/// (`FINGERS_REPEAT_MS` in the web core).
pub const PAGE_STALE: Duration = Duration::from_secs(2);
/// How often a screen that takes no contacts is said to.
const WARN_EVERY: Duration = Duration::from_secs(5);

/// A finger on a page: the page's connection, and the number the page gives the finger.
type Finger = (u64, i64);

/// Every finger of one page, by its number and the desktop's pixel it is on.
#[derive(Clone, Debug, Default)]
pub struct TouchSample {
    pub page: u64,
    pub fingers: Vec<(i64, (i32, i32))>,
    /// The fingers that are gone since the last sample did not lift: the browser took them.
    pub canceled: bool,
}

/// One contact of a frame, in Windows' terms.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Contact {
    /// Below [`CONTACTS`].
    pub id: u32,
    pub pointer_flags: u32,
    /// The desktop's pixel.
    pub at: (i32, i32),
}

/// A touchscreen of the host's.
pub trait TouchPanel: Send {
    /// Give the host one frame: every contact there is.
    ///
    /// # Errors
    /// The host did not take it, and has lost the contacts.
    fn inject(&mut self, frame: &[Contact]) -> Result<(), String>;
}

/// A contact the host has.
#[derive(Clone, Copy)]
struct Down {
    finger: Finger,
    id: u32,
    at: (i32, i32),
}

impl Down {
    fn contact(&self, pointer_flags: u32) -> Contact {
        Contact {
            id: self.id,
            pointer_flags,
            at: self.at,
        }
    }
}

const TOUCHING: u32 = pointer::INRANGE | pointer::INCONTACT;

/// The screen, and the fingers on it as the host last had them.
#[derive(Default)]
pub struct Fingers {
    panel: Option<Box<dyn TouchPanel>>,
    down: Vec<Down>,
    /// Fingers still on a page's glass whose contact is over, or never was.
    lost: Vec<Finger>,
    /// The finger that is the pointer.
    pointing: Option<Finger>,
    /// When each page with fingers down last said so.
    heard: HashMap<u64, Instant>,
    /// When the last frame went out.
    said: Option<Instant>,
    warned: Option<Instant>,
}

impl Fingers {
    /// Take contacts to `panel`.
    pub fn use_panel(&mut self, panel: Box<dyn TouchPanel>) {
        self.panel = Some(panel);
    }

    /// When [`Self::keep_alive`] has something to do; `None` with no finger down.
    pub fn due(&self) -> Option<Instant> {
        if self.heard.is_empty() {
            return None;
        }
        self.said.map(|at| at + KEEP_ALIVE)
    }

    /// Say the contacts again as they are, without those of pages gone silent.
    pub fn keep_alive(&mut self, link: &dyn XLink, now: Instant) {
        if self.due().is_none_or(|due| now < due) {
            return;
        }
        self.said = Some(now);
        let stale = |at: &Instant| now.duration_since(*at) >= PAGE_STALE;
        let silent: Vec<u64> = self
            .heard
            .iter()
            .filter(|(_, at)| stale(at))
            .map(|(&page, _)| page)
            .collect();
        if silent.is_empty() {
            self.reach(link);
            let still = self.frame(|_| pointer::UPDATE);
            self.say(&still, now);
        }
        for page in silent {
            self.cancel(link, Some(page), now);
        }
    }

    /// Take `page`'s fingers away, or every page's. One the page still has down when it speaks
    /// again is one the host lost, and does not land anew.
    pub fn cancel(&mut self, link: &dyn XLink, page: Option<u64>, now: Instant) {
        let pages: Vec<u64> = match page {
            Some(page) => vec![page],
            None => self.heard.keys().copied().collect(),
        };
        for page in pages {
            let gone = TouchSample {
                page,
                canceled: true,
                ..TouchSample::default()
            };
            let on_glass = self.on_glass(page);
            self.sample(link, &gone, now);
            self.lost.extend(on_glass);
        }
        // Those of a page that never comes back are let go in time.
        let over = self.lost.len().saturating_sub(MOST_LOST);
        self.lost.drain(..over);
    }

    /// Take the fingers of one page from how they were to how `sample` says they are.
    pub fn sample(&mut self, link: &dyn XLink, sample: &TouchSample, now: Instant) {
        let page = sample.page;
        if sample.fingers.is_empty() {
            self.heard.remove(&page);
        } else {
            self.heard.insert(page, now);
            self.said.get_or_insert(now);
        }
        let of = |finger: Finger| {
            let at = sample.fingers.iter().find(|(n, _)| (page, *n) == finger);
            at.map(|(_, at)| *at)
        };
        self.lost.retain(|f| f.0 != page || of(*f).is_some());
        if self.reach(link) {
            self.point(link, sample);
            return;
        }
        for down in &mut self.down {
            if let Some(at) = of(down.finger) {
                down.at = at;
            }
        }
        let up = pointer::UP
            | if sample.canceled {
                pointer::CANCELED
            } else {
                0
            };
        let gone = |f: Finger| f.0 == page && of(f).is_none();
        let mut frame = self.frame(|f| if gone(f) { up } else { pointer::UPDATE });
        let mut landed = Vec::new();
        for (number, at) in &sample.fingers {
            let finger = (page, *number);
            let known = |d: &Down| d.finger == finger;
            if self.lost.contains(&finger) || self.down.iter().chain(&landed).any(known) {
                continue;
            }
            // Not the number of a contact that leaves in this very frame.
            let free = |id: &u32| !frame.iter().any(|c: &Contact| c.id == *id);
            let Some(id) = (0..CONTACTS as u32).find(free) else {
                self.lost.push(finger);
                continue;
            };
            let down = Down {
                finger,
                id,
                at: *at,
            };
            frame.push(down.contact(TOUCHING | pointer::DOWN));
            landed.push(down);
        }
        self.down.retain(|d| !gone(d.finger));
        self.down.extend(landed);
        self.say(&frame, now);
    }

    /// Every contact with what `change` says of its finger: [`pointer::UPDATE`], or how it ends.
    fn frame(&self, change: impl Fn(Finger) -> u32) -> Vec<Contact> {
        let contact = |down: &Down| {
            let change = change(down.finger);
            let touching = if change == pointer::UPDATE {
                TOUCHING
            } else {
                0
            };
            down.contact(touching | change)
        };
        self.down.iter().map(contact).collect()
    }

    /// Give the host `frame`. One it does not take ends every contact.
    fn say(&mut self, frame: &[Contact], now: Instant) {
        let Some(panel) = self.panel.as_mut().filter(|_| !frame.is_empty()) else {
            return;
        };
        self.said = Some(now);
        if let Err(e) = panel.inject(frame) {
            self.lost.extend(self.down.drain(..).map(|d| d.finger));
            if self
                .warned
                .is_none_or(|at| now.duration_since(at) >= WARN_EVERY)
            {
                self.warned = Some(now);
                warn!(target: "input", "Windows did not take the fingers' input: {e}");
            }
        }
    }

    /// Whether only the pointer gets through. As that changes, what is down one way ends there,
    /// and does not begin the other.
    fn reach(&mut self, link: &dyn XLink) -> bool {
        let pointer_only = link.pointer_only();
        if pointer_only && !self.down.is_empty() {
            let end = self.frame(|_| pointer::UP | pointer::CANCELED);
            self.lost.extend(self.down.drain(..).map(|d| d.finger));
            if let Some(panel) = &mut self.panel {
                // The desktop they were on may be gone already, and they with it.
                let _ = panel.inject(&end);
            }
        }
        if !pointer_only && let Some(finger) = self.pointing.take() {
            link.fake_button(1, false);
            link.flush();
            self.lost.push(finger);
        }
        pointer_only
    }

    /// The first finger down is the pointer, any other nothing.
    fn point(&mut self, link: &dyn XLink, sample: &TouchSample) {
        let axis = |v: i32| v.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
        let motion = |at: (i32, i32)| link.fake_motion(axis(at.0), axis(at.1), false);
        if let Some(finger) = self.pointing.filter(|f| f.0 == sample.page) {
            match sample.fingers.iter().find(|(n, _)| *n == finger.1) {
                Some((_, at)) => motion(*at),
                None => {
                    link.fake_button(1, false);
                    self.pointing = None;
                }
            }
        }
        for (number, at) in &sample.fingers {
            let finger = (sample.page, *number);
            if self.pointing == Some(finger) || self.lost.contains(&finger) {
                continue;
            }
            if self.pointing.is_none() {
                self.pointing = Some(finger);
                motion(*at);
                link.fake_button(1, true);
            } else {
                self.lost.push(finger);
            }
        }
        link.flush();
    }

    /// The fingers of `page` that are down as far as it said.
    fn on_glass(&self, page: u64) -> Vec<Finger> {
        let down = self.down.iter().map(|d| d.finger);
        let all = down.chain(self.pointing).chain(self.lost.iter().copied());
        all.filter(|f| f.0 == page).collect()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;
    use std::sync::{Arc, Mutex};

    use super::super::x11_keyboard::testing::FakeLink;
    use super::*;

    const DOWN: u32 = TOUCHING | pointer::DOWN;
    const STILL: u32 = TOUCHING | pointer::UPDATE;
    const CANCEL: u32 = pointer::UP | pointer::CANCELED;

    /// A screen that keeps its frames, and refuses the next one where told to.
    #[derive(Clone, Default)]
    struct Screen {
        frames: Arc<Mutex<Vec<Vec<Contact>>>>,
        refuses: Arc<Mutex<bool>>,
    }

    impl TouchPanel for Screen {
        fn inject(&mut self, frame: &[Contact]) -> Result<(), String> {
            self.frames.lock().unwrap().push(frame.to_vec());
            if std::mem::take(&mut *self.refuses.lock().unwrap()) {
                return Err("refused".into());
            }
            Ok(())
        }
    }

    struct Rig {
        fingers: Fingers,
        screen: Screen,
        link: FakeLink,
        now: Instant,
    }

    type Seen = Vec<Vec<(u32, u32, (i32, i32))>>;

    impl Rig {
        fn new() -> Self {
            let screen = Screen::default();
            let mut fingers = Fingers::default();
            fingers.use_panel(Box::new(screen.clone()));
            Self {
                fingers,
                screen,
                link: FakeLink::new(HashMap::new(), Vec::new()),
                now: Instant::now(),
            }
        }

        /// The frames since the last look, each contact as its number, flags, and position.
        fn seen(&self) -> Seen {
            let frames = std::mem::take(&mut *self.screen.frames.lock().unwrap());
            let contact = |c: &Contact| (c.id, c.pointer_flags, c.at);
            frames
                .iter()
                .map(|frame| frame.iter().map(contact).collect())
                .collect()
        }

        fn say(&mut self, page: u64, fingers: &[(i64, (i32, i32))], canceled: bool) -> Seen {
            let sample = TouchSample {
                page,
                fingers: fingers.to_vec(),
                canceled,
            };
            self.fingers.sample(&self.link, &sample, self.now);
            self.seen()
        }

        /// Let `ms` pass, the thread waking whenever a frame is due.
        fn wait(&mut self, ms: u64) -> Seen {
            let end = self.now + Duration::from_millis(ms);
            while let Some(due) = self.fingers.due().filter(|due| *due <= end) {
                self.now = self.now.max(due);
                self.fingers.keep_alive(&self.link, self.now);
            }
            self.now = end;
            self.seen()
        }

        fn buttons(&self) -> Vec<(u8, bool)> {
            std::mem::take(&mut self.link.recorded.lock().unwrap().buttons)
        }
    }

    #[test]
    fn two_fingers_land_move_and_lift_each_as_its_own_contact() {
        let mut rig = Rig::new();
        assert_eq!(rig.say(1, &[(7, (10, 20))], false), [[(0, DOWN, (10, 20))]]);
        assert_eq!(
            rig.say(1, &[(7, (11, 20)), (-3, (50, 60))], false),
            [[(0, STILL, (11, 20)), (1, DOWN, (50, 60))]],
            "one moves as the other lands, in one frame"
        );
        assert_eq!(
            rig.say(1, &[(-3, (51, 60)), (9, (1, 1))], false),
            [[
                (0, pointer::UP, (11, 20)),
                (1, STILL, (51, 60)),
                (2, DOWN, (1, 1))
            ]],
            "one lifts where it was last, and its number is not another's in that frame"
        );
        assert_eq!(
            rig.say(1, &[], false),
            [[(1, pointer::UP, (51, 60)), (2, pointer::UP, (1, 1))]]
        );
        assert_eq!(rig.say(1, &[], false), Seen::new());
        assert_eq!(rig.fingers.due(), None);
    }

    #[test]
    fn a_finger_held_still_is_said_again_until_its_page_falls_silent() {
        let mut rig = Rig::new();
        rig.say(1, &[(0, (10, 20))], false);
        let said = rig.wait(1000);
        assert_eq!(said.len(), 20, "every 50 ms");
        assert!(said.iter().all(|f| *f == [(0, STILL, (10, 20))]));
        rig.say(1, &[(0, (10, 20))], false);
        assert!(rig.wait(1900).iter().all(|f| f[0].1 == STILL));
        let end = rig.wait(1000);
        assert_eq!(
            end.last().unwrap(),
            &[(0, CANCEL, (10, 20))],
            "2 s after the page last spoke"
        );
        assert_eq!(rig.fingers.due(), None);
        assert_eq!(
            rig.say(1, &[(0, (300, 300))], false),
            Seen::new(),
            "the finger that comes back was never lifted"
        );
        rig.say(1, &[], false);
        assert_eq!(rig.say(1, &[(0, (5, 5))], false), [[(0, DOWN, (5, 5))]]);
    }

    #[test]
    fn pages_share_the_screen_and_one_that_leaves_takes_its_own_fingers() {
        let mut rig = Rig::new();
        rig.say(1, &[(0, (10, 10))], false);
        assert_eq!(
            rig.say(2, &[(0, (90, 90))], false),
            [[(0, STILL, (10, 10)), (1, DOWN, (90, 90))]]
        );
        rig.fingers.cancel(&rig.link, Some(1), rig.now);
        assert_eq!(
            rig.seen(),
            [[(0, CANCEL, (10, 10)), (1, STILL, (90, 90))]],
            "a page that is gone clicks nothing"
        );
        rig.fingers.cancel(&rig.link, None, rig.now);
        assert_eq!(rig.seen(), [[(1, CANCEL, (90, 90))]]);
    }

    #[test]
    fn a_finger_past_what_the_screen_takes_waits_for_its_next_landing() {
        let mut rig = Rig::new();
        let hands: Vec<_> = (0..11).map(|n| (n, (n as i32, 0))).collect();
        assert_eq!(rig.say(1, &hands, false)[0].len(), CONTACTS);
        assert_eq!(rig.say(1, &hands[1..], false)[0].len(), CONTACTS);
        assert_eq!(
            rig.say(1, &hands[1..], false)[0].len(),
            CONTACTS - 1,
            "it does not press in mid-air as another lifts"
        );
        rig.say(1, &hands[1..10], false);
        assert_eq!(rig.say(1, &hands[1..], false)[0].len(), CONTACTS);
    }

    #[test]
    fn a_contact_the_host_lost_presses_again_only_once_its_finger_lifted() {
        let mut rig = Rig::new();
        rig.say(1, &[(0, (10, 10))], false);
        *rig.screen.refuses.lock().unwrap() = true;
        rig.say(1, &[(0, (20, 20))], false);
        assert_eq!(rig.say(1, &[(0, (30, 30))], false), Seen::new());
        assert_eq!(
            rig.say(1, &[(0, (30, 30)), (1, (40, 40))], false),
            [[(0, DOWN, (40, 40))]],
            "a finger that lands meanwhile is one"
        );
        rig.say(1, &[(1, (40, 40))], false);
        let back = rig.say(1, &[(0, (30, 30)), (1, (40, 40))], false);
        assert_eq!(back[0][1], (1, DOWN, (30, 30)));
    }

    #[test]
    fn where_only_the_pointer_gets_through_the_first_finger_is_the_pointer() {
        let mut rig = Rig::new();
        rig.say(1, &[(0, (10, 10))], false);
        rig.link.pointer_only.store(true, Ordering::Relaxed);
        assert_eq!(
            rig.wait(50),
            [[(0, CANCEL, (10, 10))]],
            "the contact ends as the input moves to such a desktop"
        );
        rig.say(1, &[(0, (12, 12))], false);
        assert!(rig.buttons().is_empty(), "and does not press there");
        rig.say(1, &[], false);
        rig.say(1, &[(1, (-30, 40))], false);
        rig.say(1, &[(1, (-31, 40)), (2, (70, 70))], false);
        assert_eq!(rig.buttons(), [(1, true)]);
        assert_eq!(
            rig.link.recorded.lock().unwrap().motions,
            [(-30, 40, false), (-31, 40, false)]
        );
        rig.say(1, &[(2, (70, 70))], false);
        assert_eq!(rig.buttons(), [(1, false)]);
        rig.say(1, &[], false);
        rig.say(1, &[(3, (5, 5))], false);
        rig.link.pointer_only.store(false, Ordering::Relaxed);
        rig.wait(50);
        assert_eq!(
            rig.buttons(),
            [(1, true), (1, false)],
            "the button is let go as the input comes back"
        );
        assert_eq!(rig.say(1, &[(3, (6, 6))], false), Seen::new());
    }

    /// Another page's leaving (`release_held_input`) takes every finger.
    #[test]
    fn a_finger_taken_away_for_another_page_does_not_press_again() {
        let mut rig = Rig::new();
        rig.say(1, &[(7, (10, 10))], false);
        rig.fingers.cancel(&rig.link, None, rig.now);
        assert_eq!(rig.seen(), [[(0, CANCEL, (10, 10))]]);
        assert_eq!(rig.say(1, &[(7, (300, 300))], false), Seen::new());
    }
}
