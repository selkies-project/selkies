/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What Windows' media sessions say, in the terms of a player: the parts that call nothing of it, so
//! they are tested on every platform.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Windows' ticks of 100 nanoseconds in a second.
const TICKS: f64 = 10_000_000.0;

/// From the start of Windows' clock, 1601, to that of Unix'.
const EPOCH: Duration = Duration::from_secs(11_644_473_600);

/// Where a session is in what it plays, in Windows' ticks.
#[derive(Clone, Copy, Debug, Default)]
pub struct Timeline {
    pub start: i64,
    pub end: i64,
    pub position: i64,
    /// When the position was that, on Windows' clock; 0 where the application never said.
    pub updated: i64,
}

impl Timeline {
    /// Seconds from the start to the end, 0 where the application does not say.
    pub fn length(&self) -> f64 {
        seconds(self.end.saturating_sub(self.start))
    }

    /// Seconds into the track at `now`. An application says its position now and then, and it runs
    /// on from there while it plays.
    pub fn position(&self, now: SystemTime, rate: Option<f64>) -> f64 {
        let said = seconds(self.position.saturating_sub(self.start));
        let now = now.duration_since(UNIX_EPOCH).unwrap_or_default() + EPOCH;
        let passed = now.as_secs_f64() - seconds(self.updated);
        let run = match rate {
            Some(rate) if self.updated > 0 && passed > 0.0 => passed * rate,
            _ => 0.0,
        };
        if self.length() > 0.0 {
            (said + run).min(self.length())
        } else {
            said + run
        }
    }

    /// The position to ask for to be `place` into the track.
    pub fn at(&self, place: Duration) -> i64 {
        let ticks = i64::try_from(place.as_nanos() / 100).unwrap_or(i64::MAX);
        let at = self.start.saturating_add(ticks);
        if self.end > self.start {
            at.min(self.end)
        } else {
            at
        }
    }
}

/// Ticks in seconds, 0 for a negative count.
fn seconds(ticks: i64) -> f64 {
    ticks.max(0) as f64 / TICKS
}

/// The names of the sessions whose applications are `ids`, each its own: a further session of one
/// application ends in `.instance` and its number, as a player's on a session bus does.
pub fn names(ids: &[String]) -> Vec<String> {
    let nth = |i: usize| ids[..i].iter().filter(|id| **id == ids[i]).count();
    let name = |i: usize| match nth(i) {
        0 => ids[i].clone(),
        n => format!("{}.instance{n}", ids[i]),
    };
    (0..ids.len()).map(name).collect()
}

/// A name for people out of an application's identifier, where Windows knows no better: its
/// program without the folder and `.exe`, or a package's own name.
pub fn application_name(id: &str) -> &str {
    let id = id.split_once(".instance").map_or(id, |(own, _)| own);
    let program = id.rsplit(['\\', '/']).next().unwrap_or(id);
    if let Some((stem, end)) = program.rsplit_once('.')
        && end.eq_ignore_ascii_case("exe")
    {
        return stem;
    }
    // `Publisher.Application_hash!Entry`
    let Some((family, _)) = program.split_once('!') else {
        return program;
    };
    let package = family.split_once('_').map_or(family, |(name, _)| name);
    package.rsplit('.').next().unwrap_or(package)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECOND: i64 = 10_000_000;

    #[test]
    fn a_position_runs_on_from_where_the_application_said_it() {
        let said = EPOCH.as_secs() as i64 * SECOND + 1000 * SECOND;
        let now = UNIX_EPOCH + Duration::from_secs(1010);
        let mut line = Timeline {
            start: 5 * SECOND,
            end: 105 * SECOND,
            position: 25 * SECOND,
            updated: said,
        };
        assert_eq!(line.length(), 100.0);
        assert!((line.position(now, Some(1.5)) - 35.0).abs() < 0.001);
        assert_eq!(line.position(now, None), 20.0, "paused, it stays");
        let end = UNIX_EPOCH + Duration::from_secs(5000);
        assert_eq!(line.position(end, Some(1.0)), 100.0, "to its end at most");
        let before = UNIX_EPOCH + Duration::from_secs(990);
        assert_eq!(
            line.position(before, Some(1.0)),
            20.0,
            "a clock that was set back"
        );
        line.updated = 0;
        assert_eq!(line.position(now, Some(1.0)), 20.0, "it never said when");
        line.end = 0;
        assert_eq!(line.length(), 0.0);
    }

    #[test]
    fn a_seek_counts_from_the_start_and_stays_within_the_end() {
        let line = Timeline {
            start: 5 * SECOND,
            end: 105 * SECOND,
            ..Timeline::default()
        };
        assert_eq!(line.at(Duration::from_secs(10)), 15 * SECOND);
        assert_eq!(line.at(Duration::from_secs(500)), 105 * SECOND);
        let endless = Timeline::default();
        assert_eq!(endless.at(Duration::from_secs(10)), 10 * SECOND);
        assert_eq!(endless.at(Duration::MAX), i64::MAX);
    }

    #[test]
    fn every_session_has_a_name_of_its_own() {
        let ids = ["chrome", "vlc.exe", "chrome", "chrome"].map(String::from);
        assert_eq!(
            names(&ids),
            ["chrome", "vlc.exe", "chrome.instance1", "chrome.instance2"]
        );
    }

    #[test]
    fn an_identifier_becomes_a_name_for_people() {
        for (id, name) in [
            ("Spotify.exe", "Spotify"),
            (r"C:\Program Files\VideoLAN\VLC\vlc.EXE", "vlc"),
            (
                "Microsoft.ZuneMusic_8wekyb3d8bbwe!Microsoft.ZuneMusic",
                "ZuneMusic",
            ),
            ("MSEdge", "MSEdge"),
            ("chrome.instance2", "chrome"),
        ] {
            assert_eq!(application_name(id), name);
        }
    }
}
