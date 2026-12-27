/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The stream follows the window: no picture is sent to one that nobody can see, and where the user
//! chose so its rate is the screen's.
//!
//! A window that is minimized, covered, or put away with its program stops its display's picture
//! after a moment, and has it back as soon as it is seen; the last picture stands until then. The
//! sound goes on. The host says each turn what it knows ([`FrontController::look`]).

use std::time::{Duration, Instant};

use selkies_ui::rules::FOLLOW_DISPLAY;
use serde_json::{Map, Value};

use super::{FrontController, PADS, UiCommand};

/// How long a window is out of sight before its picture stops: switching between programs takes
/// it away for less.
const HOLD: Duration = Duration::from_millis(500);
/// How long a picture that was asked for again has to come before it is asked for once more, and
/// how often that is.
const OVERDUE: Duration = Duration::from_secs(3);
const AGAIN: u8 = 3;

/// Whether one window's picture is wanted, and what its server was told of that.
#[derive(Debug, Default)]
pub struct Seen {
    hidden: Option<Instant>,
    /// Whether the picture was stopped for want of anybody to see it.
    stopped: bool,
    /// Whether the server asked for the window's coming and going, and what it was told last.
    asked: bool,
    told: Option<bool>,
    /// When the picture was asked for again, how often since, and the count of pictures then.
    awaited: Option<(Instant, u8, u64)>,
}

impl Seen {
    /// The server wants to know of the window (`PAGE_VISIBILITY`).
    pub fn ask(&mut self) {
        (self.asked, self.told) = (true, None);
    }

    /// Another connection, whose server knows nothing yet and sends the picture.
    pub fn connected(&mut self) {
        *self = Self {
            hidden: self.hidden,
            ..Self::default()
        };
    }

    /// Takes the window's word that it is `seen` or not, and returns what the server is told.
    /// `on` is whether the user has the picture on, and `pictures` counts those that came.
    pub fn look(&mut self, seen: bool, on: bool, pictures: u64, now: Instant) -> Vec<&'static str> {
        let mut says = Vec::new();
        if self.asked && self.told != Some(seen) {
            self.told = Some(seen);
            says.push(if seen { "PAGE_SHOWN" } else { "PAGE_HIDDEN" });
        }
        if !on {
            // It is off already, and stays off.
            (self.stopped, self.awaited) = (false, None);
            self.hidden = (!seen).then_some(now);
            return says;
        }
        if !seen {
            let since = *self.hidden.get_or_insert(now);
            self.awaited = None;
            if !self.stopped && now.duration_since(since) >= HOLD {
                self.stopped = true;
                says.push("STOP_VIDEO");
            }
            return says;
        }
        self.hidden = None;
        if self.stopped {
            self.stopped = false;
            self.awaited = Some((now, 0, pictures));
            says.push("START_VIDEO");
        }
        if let Some((since, times, before)) = self.awaited {
            if pictures != before || times >= AGAIN {
                self.awaited = None;
            } else if now.duration_since(since) >= OVERDUE {
                self.awaited = Some((now, times + 1, before));
                says.push("START_VIDEO");
            }
        }
        says
    }

    /// Whether the picture was stopped here for want of anybody to see it, or was asked for again
    /// since and did not come yet.
    pub const fn has_stopped(&self) -> bool {
        self.stopped || self.awaited.is_some()
    }

    /// The window is gone at once, as a phone's as its program is put away.
    pub fn gone(&mut self, now: Instant) {
        self.hidden = now.checked_sub(HOLD).or(Some(now));
    }
}

/// The rate that matches a screen of `hz` within what a server allows: its own, or the largest
/// whole part of it, so that each frame stands for a whole number of the screen's turns.
fn matching(hz: f64, least: f64, most: f64) -> f64 {
    let part = (hz / most).ceil().max(1.0);
    let rate = hz / part;
    if rate >= least {
        rate
    } else {
        // A server may name a least above its most.
        hz.clamp(least, most.max(least))
    }
}

/// The rate a screen's thousandths of a turn a second stand for: a whole one, or one of
/// television's a thousandth below it, where one is near.
#[must_use]
pub fn rate_of(millihertz: u32) -> f64 {
    let hz = f64::from(millihertz) / 1000.0;
    let (whole, television) = (hz.round(), (hz * 1.001).round() / 1.001);
    let near = |rate: f64| (rate - hz).abs() <= 0.0002 * hz;
    if near(television) && (television - hz).abs() < (whole - hz).abs() {
        television
    } else if near(whole) {
        whole
    } else {
        hz
    }
}

impl FrontController {
    /// Tells the server of the primary window: whether anybody sees it, and its screen's rate.
    pub fn look(&mut self, seen: bool, refresh: Option<f64>, now: Instant) {
        if refresh.is_some() && self.refresh != refresh {
            self.refresh = refresh;
            self.ui.state.device.refresh = refresh.map(|hz| hz.round() as u32);
            self.ui.mark_dirty();
            if self.ui.state.word("framerate") == FOLLOW_DISPLAY {
                self.send_rate();
            }
        }
        if self.has_active_session() {
            let on = self.ui.state.on("video_enabled");
            for verb in self.seen.look(seen, on, self.pictures, now) {
                self.send_control(verb.to_owned());
            }
        }
    }

    /// A connection was made, over which the server sends the picture until it is told not to.
    pub(super) fn met_anew(&mut self) {
        self.seen.connected();
        self.hear_anew();
        if !self.ui.state.on("video_enabled") {
            self.send_control("STOP_VIDEO".to_owned());
        }
        if self.ui.state.trackpad() {
            self.point_here(true);
        }
        // Files asked for while there was no connection are listed now.
        if self.ui.state.files.error.is_some() {
            let path = self.ui.state.files.cwd.clone();
            self.execute_ui_command(UiCommand::BrowseFiles { path });
        }
    }

    /// Asks for the rate the user picked, the screen's where it is to follow that.
    pub(super) fn send_rate(&self) {
        let rate = self.on_the_wire("framerate", self.ui.state.value("framerate"));
        if let Some(rate) = rate {
            self.forward_single_setting("framerate", rate);
        }
    }

    /// What the server is told a setting is, or nothing where it is not known yet.
    pub(super) fn on_the_wire(&self, key: &str, value: Value) -> Option<Value> {
        if key != "framerate" || value.as_str() != Some(FOLLOW_DISPLAY) {
            return Some(value);
        }
        let server = self.ui.state.settings.server_setting(key)?;
        let side = |side: Option<f64>, else_: f64| side.unwrap_or(else_);
        let rate = matching(
            self.refresh?,
            side(server.min, 1.0),
            side(server.max, f64::MAX),
        );
        Some(if rate.fract() == 0.0 {
            Value::from(rate as u64)
        } else {
            Value::from(rate)
        })
    }

    /// The picks as the server is told them.
    pub(super) fn picks_on_the_wire(&self) -> Map<String, Value> {
        let picks = self.vault.prefs.picks.iter();
        picks
            .filter(|(key, _)| *key != PADS)
            .filter_map(|(key, value)| {
                let value = self.on_the_wire(key, value.clone())?;
                Some((key.clone(), value))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(begun: Instant, ms: u64) -> Instant {
        begun + Duration::from_millis(ms)
    }

    #[test]
    fn a_window_out_of_sight_stops_its_picture_and_has_it_back_at_once() {
        let (mut seen, now) = (Seen::default(), Instant::now());
        assert!(seen.look(true, true, 5, now).is_empty());
        assert!(seen.look(false, true, 5, at(now, 100)).is_empty());
        assert!(
            seen.look(true, true, 5, at(now, 300)).is_empty(),
            "a moment"
        );
        assert!(seen.look(false, true, 5, at(now, 400)).is_empty());
        assert_eq!(seen.look(false, true, 5, at(now, 900)), ["STOP_VIDEO"]);
        assert!(seen.look(false, true, 5, at(now, 9000)).is_empty(), "once");
        assert_eq!(seen.look(true, true, 5, at(now, 9001)), ["START_VIDEO"]);
        assert!(seen.look(true, true, 6, at(now, 20_000)).is_empty());
    }

    #[test]
    fn a_picture_that_does_not_come_back_is_asked_for_again() {
        let (mut seen, now) = (Seen::default(), Instant::now());
        seen.gone(now);
        assert_eq!(seen.look(false, true, 5, now), ["STOP_VIDEO"], "at once");
        assert_eq!(seen.look(true, true, 5, at(now, 10)), ["START_VIDEO"]);
        let mut asked = 0;
        for second in 1..60 {
            asked += seen.look(true, true, 5, at(now, second * 1000)).len();
        }
        assert_eq!(asked, usize::from(AGAIN));
    }

    #[test]
    fn a_picture_the_user_has_off_stays_off() {
        let (mut seen, now) = (Seen::default(), Instant::now());
        assert!(seen.look(false, false, 0, now).is_empty());
        assert!(seen.look(false, false, 0, at(now, 5000)).is_empty());
        assert!(seen.look(true, false, 0, at(now, 6000)).is_empty());
    }

    #[test]
    fn a_server_that_asks_is_told_and_one_met_again_anew() {
        let (mut seen, now) = (Seen::default(), Instant::now());
        seen.ask();
        assert_eq!(seen.look(true, true, 0, now), ["PAGE_SHOWN"]);
        assert_eq!(seen.look(false, true, 0, at(now, 1)), ["PAGE_HIDDEN"]);
        assert_eq!(seen.look(false, true, 0, at(now, 600)), ["STOP_VIDEO"]);
        seen.connected();
        assert_eq!(seen.look(false, true, 0, at(now, 700)), ["STOP_VIDEO"]);
        seen.ask();
        assert_eq!(seen.look(false, true, 0, at(now, 800)), ["PAGE_HIDDEN"]);
    }

    #[test]
    fn the_rate_is_the_screens_or_a_whole_part_of_it() {
        assert_eq!(matching(60.0, 8.0, 240.0), 60.0);
        assert_eq!(matching(144.0, 8.0, 120.0), 72.0);
        assert_eq!(matching(240.0, 8.0, 60.0), 60.0);
        assert_eq!(matching(50.0, 60.0, 120.0), 60.0);
        assert_eq!(matching(75.0, 50.0, 60.0), 60.0, "no part is allowed");
        assert_eq!(matching(60.0, 100.0, 50.0), 100.0, "a least above the most");
        assert_eq!(rate_of(60_000), 60.0);
        assert_eq!(rate_of(143_998), 144.0);
        assert!((rate_of(59_940) - 60_000.0 / 1001.0).abs() < 1e-9);
        assert_eq!(rate_of(47_500), 47.5);
    }
}
