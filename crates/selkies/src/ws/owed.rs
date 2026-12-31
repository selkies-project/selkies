/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The rate a queue cut a target from, owed until its path says whether it carries it, over both
//! transports.
//!
//! What came through behind a queue is the path's rate only where the stream made that queue.
//! Another flow's holds up as little as the stream sent meanwhile, and what it loses there less,
//! and none of the stream's own feedback tells the two apart. So the cut stands, and the path is
//! asked once the queue is gone ([`TrainRun::asks`]).

use crate::ws::steer::CongestionSteer;
use crate::ws::trains::{TrainEnd, TrainRun};

/// The target `kbps` a queue cut, with the steer that held it.
#[derive(Clone, Debug)]
pub struct Before {
    pub steer: CongestionSteer,
    pub kbps: f64,
    /// Whether a cut had shown a capped CRF display's peak its path (`DisplayLink::peak_settled`).
    pub peak_settled: bool,
    /// What the session's audio takes of the path beside it, in kbps.
    pub audio_kbps: f64,
}

/// What the path said of the rate owed.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Answer {
    /// Nothing yet.
    Awaited,
    /// It does not carry it now: the cut stands.
    No,
    /// It carries `crossed_kbps`: the target goes to `kbps`, of the `before_kbps` owed, and where
    /// that is all of it `peak_settled` is as it was before the cut.
    Carries {
        kbps: f64,
        crossed_kbps: f64,
        before_kbps: f64,
        peak_settled: Option<bool>,
    },
}

#[derive(Clone, Debug)]
struct Owed {
    before: Before,
    /// What the path delivered as it was cut, in kbps.
    read_kbps: f64,
    /// Whether the queue it was cut for has been gone since.
    cleared: bool,
    /// When the run on its way was sent.
    asked_at: Option<f64>,
}

/// A display's rate owed, and how its path answered for the last ones.
#[derive(Clone, Debug)]
pub struct OwedRate {
    owed: Option<Owed>,
    /// The most a cut has read of the path since one was given back, that one's too, in kbps, until
    /// a tick without a queue delivers more: what the path answered for is unproven as long.
    given_back: Option<f64>,
    /// When the path may next be asked, and how long a run it spreads puts that off.
    ask_at: f64,
    wait_s: f64,
}

impl Default for OwedRate {
    fn default() -> Self {
        OwedRate {
            owed: None,
            given_back: None,
            ask_at: 0.0,
            wait_s: Self::WAIT_S,
        }
    }
}

impl OwedRate {
    /// How long after a run it spread, or answered for more than it carried, a path is asked again,
    /// whatever cuts come meanwhile, doubling to `WAIT_MAX_S` until it carries more than a cut
    /// read: a train stands in a narrow path ahead of the stream.
    const WAIT_S: f64 = 1.0;
    const WAIT_MAX_S: f64 = 30.0;
    /// How many times the target in force a rate is worth asking for, and an answer taking: less
    /// the climb wins back in a moment.
    const GAIN: f64 = 1.25;
    /// How long a run is waited for.
    const LOST_S: f64 = 2.0;

    /// Whether a rate is owed.
    pub fn is_some(&self) -> bool {
        self.owed.is_some()
    }

    /// Whether a run that asks for it is on its way.
    pub fn asked(&self) -> bool {
        self.owed
            .as_ref()
            .is_some_and(|owed| owed.asked_at.is_some())
    }

    /// Take in a tick that read no queue, over which the path delivered `delivered_kbps`.
    pub fn clean(&mut self, delivered_kbps: f64) {
        if self
            .given_back
            .is_some_and(|read| delivered_kbps * CongestionSteer::NEAR > read)
        {
            self.given_back = None;
            self.wait_s = Self::WAIT_S;
        }
        if let Some(owed) = self.owed.as_mut() {
            owed.cleared = true;
        }
    }

    /// Leave the target `before` a queue cut it owed, the path having delivered `read_kbps`; not
    /// where it is `known` to hold less. Whether a run on its way asks for nothing any more.
    ///
    /// A cut that reads what the last one given back had read, nothing more having come through
    /// between them, is the path's own: a hop that lets a burst by at once would answer for a rate
    /// it does not carry.
    pub fn cut(&mut self, before: Before, read_kbps: f64, known: bool, now: f64) -> bool {
        let again = self
            .given_back
            .is_some_and(|read| read_kbps >= read * (1.0 - CongestionSteer::MARK_BAND));
        if let Some(read) = self.given_back.as_mut() {
            *read = read.max(read_kbps);
            self.put_off(now);
        }
        if let Some(owed) = (self.owed.as_mut()).filter(|owed| owed.before.kbps >= before.kbps) {
            if !owed.cleared || read_kbps < before.kbps * CongestionSteer::CARRIED_SHARE {
                owed.read_kbps = read_kbps;
                return false;
            }
            // Under the lower target the stream filled the path, and queued on it again.
            return self.forget();
        }
        let dropped = self.forget();
        if !again && !known {
            self.owed = Some(Owed {
                before,
                read_kbps,
                cleared: false,
                asked_at: None,
            });
        }
        dropped
    }

    /// Ask no more until the wait is over, and wait twice as long the next time.
    fn put_off(&mut self, now: f64) {
        self.ask_at = now + self.wait_s;
        self.wait_s = (self.wait_s * 2.0).min(Self::WAIT_MAX_S);
    }

    /// Owe nothing any more; whether a run that asks is on its way.
    pub fn forget(&mut self) -> bool {
        self.owed.take().is_some_and(|owed| owed.asked_at.is_some())
    }

    /// Owe nothing any more where the target is back at `kbps` by itself; whether a run that asks
    /// is on its way.
    pub fn reached(&mut self, kbps: f64) -> bool {
        self.owed
            .as_ref()
            .is_some_and(|owed| kbps >= owed.before.kbps)
            && self.forget()
    }

    /// The run to ask the path of a target at `kbps` with, no train of it over `most` bytes, where
    /// enough more is owed (`GAIN`) and it is time.
    pub fn ask(&mut self, kbps: f64, most: usize, now: f64) -> Option<TrainRun> {
        let owed = self.owed.as_mut()?;
        if owed.asked_at.is_some() || now < self.ask_at || kbps * Self::GAIN > owed.before.kbps {
            return None;
        }
        owed.asked_at = Some(now);
        Some(TrainRun::asks(owed.before.kbps, most))
    }

    /// Take the path's answer: the rate its trains crossed it at, less the steer's headroom and the
    /// audio, as far as the one owed. `ended` is how the run did, `late` whether it cannot be read, and
    /// `current_kbps` the target in force. `steer` is then as it was before the cut, or where the
    /// path carries less than was owed, has read it as widened.
    pub fn answer(
        &mut self,
        ended: Option<TrainEnd>,
        late: bool,
        steer: &mut CongestionSteer,
        current_kbps: f64,
        now: f64,
    ) -> Answer {
        let Some(asked_at) = self.owed.as_ref().and_then(|owed| owed.asked_at) else {
            return Answer::Awaited;
        };
        if !late && ended.is_none() && now - asked_at < Self::LOST_S {
            return Answer::Awaited;
        }
        // An answer that gives little back is the path's as the cut read it.
        let audio_kbps = self.owed.as_ref().map_or(0.0, |o| o.before.audio_kbps);
        let crossed = ended
            .and_then(|end| end.crossed_kbps())
            .map(|kbps| (kbps, kbps * CongestionSteer::HEADROOM - audio_kbps))
            .filter(|(_, room)| *room >= current_kbps * Self::GAIN);
        let Some((crossed_kbps, room)) = crossed else {
            if let Some(owed) = self.owed.as_mut() {
                owed.asked_at = None;
            }
            self.put_off(now);
            return Answer::No;
        };
        let Some(Owed {
            mut before,
            read_kbps,
            ..
        }) = self.owed.take()
        else {
            return Answer::No;
        };
        self.given_back = Some(self.given_back.unwrap_or(0.0).max(read_kbps));
        let whole = room >= before.kbps;
        if whole {
            before.steer.resume(now);
            *steer = before.steer;
        } else {
            steer.widen(room, now);
        }
        Answer::Carries {
            kbps: before.kbps.min(room),
            crossed_kbps,
            before_kbps: before.kbps,
            peak_settled: whole.then_some(before.peak_settled),
        }
    }
}
