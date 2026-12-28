/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The session's media players: what the dashboards' media controls show and drive, and what a
//! page that takes the client machine's media keys (`media_keys`) stands in for (`media_player`).
//!
//! Where the players are is a [`Source`]'s to know: the session bus on Linux ([`mpris`]), the media
//! sessions of Windows there ([`sessions_win`]). One that takes no control, or that is stopped with
//! nothing to play, is none. A browser's own player is left out while Plasma's browser integration
//! tells of the same browser: the two are one tab, the integration reads the page itself, and it
//! names the browser's process (`kde:pid`) for the other to be left out by.
//!
//! The current player is the one a page picked last, whenever it is there: the pick outlasts the
//! player, and is taken up again as the same application comes back, until a page picks another or
//! the automatic choice. It is kept for as long as the server runs. Without a pick, or while the
//! one picked is away, the choice is automatic. Left to itself ([`Players::choose`])
//! it goes only to a player that plays and is heard, the one that started last, and stays there
//! through a pause: a player that merely appears, or that is paused, is never gone to, nor is one
//! without sound, as a page's silent animation makes a browser claim to play. Whether a player is
//! heard is the sound server's to say ([`Stream`]): it has a stream that is not suspended. Where
//! the sound server cannot be asked, as on Windows, one that plays counts as heard. With no player
//! to go to there is no current one, and a page stands in for nothing, though it may still pick
//! one.
//!
//! The controller pages of the primary display are told of each change as a `media_player`
//! announcement, the same over both transports, and a page that joins is told the latest
//! ([`pending_announcement`]). Its `state` is `playing`, `paused`, `stopped`, or `none` without a
//! player, and `players` are those there are to pick from (`id`, `name`). With a player:
//! - `player` is its id, and `picked` whether a page picked it;
//! - `title`, `artist`, and `album` say what it plays, and `artwork` is the id the picture is
//!   served under ([`artwork`]), empty where there is none and null until it is read,
//!   which it is once a page asks for it (`media,artwork`);
//! - `can_next`, `can_previous`, and `can_seek` say what it takes; `shuffle` (a bool), `repeat`
//!   (`none`, `track`, or `playlist`), and `volume` (0 to 1) are null where it has none;
//! - `length` (0 where unknown) and `position` are in seconds, the latter running on from there
//!   at `rate` while it plays: a player signals a jump of its position, never its passing, so the
//!   page is told again only of one that is not where the last left it going.
//!
//! Read-only viewers are not told, since a title says what the user listens to. While no page is
//! there to be told ([`Audience`]), the players are followed still, but the sound server is not
//! asked, which is made up for as one joins.
//!
//! A page acts through `media,<action>` ([`Action`]), called on the player itself rather than
//! typed as an `XF86Audio*` key, so it works on a desktop that binds none of them and `pause`
//! never starts a player that stopped in the meantime.

pub mod artwork;
#[cfg(target_os = "linux")]
pub mod mpris;
#[cfg(windows)]
pub mod sessions_win;
#[cfg(any(windows, test))]
mod timeline;

use std::collections::HashSet;
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::response::{IntoResponse, Response};
use futures::channel::mpsc;
use futures::future::BoxFuture;
use futures::{FutureExt, StreamExt};
use http::{StatusCode, header};
use log::{debug, info, warn};
use parking_lot::Mutex;
use serde_json::{Value as Json, json};

#[cfg(target_os = "linux")]
use crate::audio::PulseNode;
use crate::http::access::{Access, Refusal, Routes};
use crate::http::auth::Grant;

/// What every name on the session bus of a player starts with, which a page is not shown.
const PREFIX: &str = "org.mpris.MediaPlayer2.";

/// The announcement's kind.
const KIND: &str = "media_player";

/// How long after a bus that was not there, or went away, it is looked for again, and how long at
/// most: a look may read the environment of every process of the user, so each one that finds
/// nothing doubles the time to the next.
const RETRY: Duration = Duration::from_secs(5);
const RETRY_MOST: Duration = Duration::from_secs(30);

/// How often a wait for the next look sees whether a page joined, which has the look made then.
const JOINED: Duration = Duration::from_secs(1);

/// How often the sound server is asked while a player plays that was not heard yet, and how long
/// until it is asked less often (`LISTEN_SLOW`).
const LISTEN: Duration = Duration::from_millis(300);
const LISTEN_SLOW: Duration = Duration::from_secs(2);

/// How long a player plays without a sound before it counts as silent: an application reports
/// that it plays before its stream runs.
const SILENT_AFTER: Duration = Duration::from_secs(3);

/// How long a page that joins may take until its transport counts it.
const JOINING: Duration = Duration::from_secs(5);

/// How many actions wait for the bus; more are dropped, since a late one would surprise.
const PRESSES: usize = 32;

/// The players a page is offered to pick from.
const OFFERED: usize = 16;

/// How far, in seconds, a position may be from where the last one told leads before it is told
/// again; reading it off the bus is off by less.
const DRIFT: f64 = 1.0;

/// The characters of a title, an artist, or an album a page is told.
const TEXT_CHARS: usize = 256;

/// What repeats, as `LoopStatus` has it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Repeat {
    None,
    Track,
    Playlist,
}

impl Repeat {
    const ALL: [Self; 3] = [Self::None, Self::Track, Self::Playlist];

    /// The name pages use.
    fn name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Track => "track",
            Self::Playlist => "playlist",
        }
    }
}

/// What a page asks of the players.
#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    Play,
    Pause,
    Stop,
    Next,
    Previous,
    /// To this place in the track.
    Seek(Duration),
    Shuffle(bool),
    Repeat(Repeat),
    /// From 0 to 1.
    Volume(f64),
    /// The player by this id is the current one, or the choice is automatic again.
    Pick(Option<String>),
    /// The current track's picture is read, for a page that shows it.
    Artwork,
}

impl Action {
    /// The action the fields of a `media,` message name, and its value: `seek,<seconds>`,
    /// `shuffle,<0|1>`, `repeat,<none|track|playlist>`, `volume,<0 to 1>`, and `pick,<id>` or
    /// `pick,` for the automatic choice.
    pub fn parse(fields: &[&str]) -> Option<Self> {
        let value = || fields.get(1).map(|value| value.trim());
        match *fields.first()? {
            "seek" => Duration::try_from_secs_f64(value()?.parse().ok()?)
                .ok()
                .map(Self::Seek),
            "shuffle" => match value()? {
                "0" => Some(Self::Shuffle(false)),
                "1" => Some(Self::Shuffle(true)),
                _ => None,
            },
            "repeat" => Repeat::ALL
                .into_iter()
                .find(|repeat| Some(repeat.name()) == value())
                .map(Self::Repeat),
            "volume" => value()?
                .parse()
                .ok()
                .filter(|volume| (0.0..=1.0).contains(volume))
                .map(Self::Volume),
            "pick" => Some(Self::Pick(
                Some(value()?.to_string()).filter(|id| !id.is_empty()),
            )),
            "artwork" => Some(Self::Artwork),
            "play" => Some(Self::Play),
            "pause" => Some(Self::Pause),
            "stop" => Some(Self::Stop),
            "next" => Some(Self::Next),
            "previous" => Some(Self::Previous),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Status {
    Playing,
    Paused,
    #[default]
    Stopped,
}

/// What a page is told of a player.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Playback {
    status: Status,
    title: String,
    artist: String,
    album: String,
    can_next: bool,
    can_previous: bool,
    /// Whether a key does anything to it: it takes control, and has something to play.
    controllable: bool,
    can_seek: bool,
    /// The track as the player names it, which a seek is addressed to.
    track: String,
    /// Seconds; 0 where the player does not say.
    length: f64,
    /// Seconds into the track, as it was read ([`Player::position`]).
    position: f64,
    rate: f64,
    shuffle: Option<bool>,
    repeat: Option<Repeat>,
    volume: Option<f64>,
    /// Where its picture is, or empty; shared, since it may be the picture itself.
    artwork: Arc<str>,
    /// The process it tells of in that one's place (`kde:pid`).
    stands_for: Option<u32>,
}

/// Who a player is.
#[derive(Debug, Default)]
pub struct Introduction {
    /// The name people know it by, where it has one.
    title: Option<String>,
    /// Its desktop entry, where it has one.
    entry: Option<String>,
    /// Its process, where the source says.
    pid: Option<u32>,
}

/// What became of a player, by its name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Change {
    /// It is there, or says something else of itself than before.
    Says(String),
    /// Its position jumped.
    Jumped(String),
    Gone(String),
}

/// Where the players are. An error is text, for the log alone.
pub trait Source {
    /// Run a listener on this source to its end.
    fn run<T>(listener: impl Future<Output = T>) -> T;

    /// The players there are now.
    fn names(&self) -> Vec<String>;

    /// The next changes, once there are any; `None` at the source's end. A future dropped before
    /// it is done loses none.
    fn changes(&mut self) -> impl Future<Output = Option<Result<Vec<Change>, String>>>;

    /// What a player plays.
    fn playback(&self, name: &str) -> impl Future<Output = Result<Playback, String>>;

    fn introduction(&self, name: &str) -> impl Future<Output = Introduction>;

    /// Have a player do an action, one for a player. It is asked with what it said last, so that a
    /// seek stays in the track it was meant for.
    fn call(
        &self,
        name: &str,
        playback: &Playback,
        action: &Action,
    ) -> impl Future<Output = Result<(), String>>;

    /// The picture at an address a player of this source gave.
    fn picture(&self, address: &str) -> BoxFuture<'static, Result<artwork::Picture, String>>;
}

/// One player there is.
#[derive(Debug)]
struct Player {
    /// The name calls go to: on the session bus the well-known one, whichever connection holds it.
    name: String,
    /// The name people know it by.
    title: String,
    /// The desktop entry it names, or empty.
    entry: String,
    /// The process that holds the name, where the bus says.
    pid: Option<u32>,
    playback: Playback,
    /// When its position was `playback`'s.
    placed: Instant,
    /// When it was last first heard playing, as a count of such starts; 0 where it never was.
    started: u64,
    /// Since when it plays; None where it does not.
    playing: Option<Instant>,
    /// Whether it was heard since.
    heard: bool,
    /// Whether the sound server was asked for long enough since, and it was not heard.
    silent: bool,
}

impl Player {
    /// Seconds into the track now: a playing one has run on since it was read, to its end.
    fn position(&self) -> f64 {
        let playback = &self.playback;
        if playback.status != Status::Playing {
            return playback.position;
        }
        let position = playback.position + self.placed.elapsed().as_secs_f64() * playback.rate;
        if playback.length > 0.0 {
            position.min(playback.length)
        } else {
            position
        }
    }

    /// Whether `other` is this very player under a longer name: one process that gave the same
    /// application's name twice, as VLC does where its control module is loaded twice, with a
    /// connection for each.
    fn is_also(&self, other: &Self) -> bool {
        self.pid.is_some()
            && self.pid == other.pid
            && application(&self.name) == application(&other.name)
            && (self.name.len(), &self.name) < (other.name.len(), &other.name)
    }
}

/// The players there are and which of them is current.
#[derive(Default)]
struct Players {
    players: Vec<Player>,
    starts: u64,
    /// The name of the player a page picked last, there or not; None for the automatic choice.
    picked: Option<String>,
    /// The player the automatic choice stands at.
    chosen: Option<String>,
}

impl Players {
    /// Say who a player is.
    fn introduce(&mut self, name: &str, who: Introduction) {
        if let Some(player) = self.players.iter_mut().find(|p| p.name == name) {
            player.pid = who.pid;
            player.entry = who.entry.unwrap_or_default();
            if let Some(title) = who.title {
                player.title = title;
            }
        }
    }

    /// The players there are to control, each once and without one another tells of in its place.
    fn offered(&self) -> impl Iterator<Item = &Player> {
        let told = |player: &Player| {
            player.pid.is_some()
                && self.players.iter().any(|other| {
                    other.name != player.name
                        && other.playback.controllable
                        && (other.playback.stands_for == player.pid || other.is_also(player))
                })
        };
        self.players
            .iter()
            .filter(move |p| p.playback.controllable && !told(p))
    }

    /// Take what a player says of itself now; whether it is a new one.
    fn update(&mut self, name: &str, playback: Playback) -> bool {
        let known = self.players.len();
        let index = match self.players.iter().position(|p| p.name == name) {
            Some(index) => index,
            None => {
                self.players.push(Player {
                    name: name.to_string(),
                    title: short_name(name).to_string(),
                    entry: String::new(),
                    pid: None,
                    playback: Playback::default(),
                    placed: Instant::now(),
                    started: 0,
                    playing: None,
                    heard: false,
                    silent: false,
                });
                self.players.len() - 1
            }
        };
        let player = &mut self.players[index];
        if playback.status != Status::Playing {
            player.playing = None;
            player.heard = false;
            player.silent = false;
        } else if player.playing.is_none() {
            player.playing = Some(Instant::now());
        }
        // A player that does not keep its position up to date says the same one all along, which
        // runs on from where it was first read.
        let kept = playback.status == Status::Playing
            && player.playback.status == Status::Playing
            && playback.position == player.playback.position
            && playback.rate == player.playback.rate
            && playback.track == player.playback.track
            && playback.title == player.playback.title;
        if !kept {
            player.placed = Instant::now();
        }
        player.playback = playback;
        self.choose();
        self.players.len() > known
    }

    /// A player says its position jumped, so the one it says next is where it is, be it the same.
    fn jumped(&mut self, name: &str) {
        if let Some(player) = self.players.iter_mut().find(|p| p.name == name) {
            player.placed = Instant::now();
        }
    }

    fn remove(&mut self, name: &str) {
        self.players.retain(|p| p.name != name);
        self.choose();
    }

    /// Forget the players of a source that ended, though not which was picked.
    fn clear(&mut self) {
        *self = Self {
            picked: self.picked.take(),
            ..Self::default()
        };
    }

    /// Prefer a player from now on, or the automatic choice. An id no player has, as of one that
    /// left as it was picked, changes nothing.
    fn pick(&mut self, id: Option<&str>) {
        let Some(id) = id else {
            self.picked = None;
            return;
        };
        if let Some(player) = self.players.iter().find(|p| short_name(&p.name) == id) {
            self.picked = Some(player.name.clone());
        }
    }

    /// How long the one that plays unheard the shortest has done so, where there is one.
    fn unheard(&self) -> Option<Duration> {
        let waiting = self.players.iter().filter(|p| !p.heard);
        waiting
            .filter_map(|p| p.playing)
            .map(|since| since.elapsed())
            .min()
    }

    /// Take the streams that play now, or None where the sound server cannot say.
    fn hear(&mut self, streams: Option<&[Stream]>) {
        let mut waiting: Vec<(Instant, &mut Player)> = self
            .players
            .iter_mut()
            .filter(|p| !p.heard)
            .filter_map(|p| Some((p.playing?, p)))
            .collect();
        // Several may be heard at once, where nobody asked as they started.
        waiting.sort_by_key(|(since, _)| *since);
        for (since, player) in waiting {
            player.heard = streams.is_none_or(|streams| streams.iter().any(|s| s.is_of(player)));
            player.silent = !player.heard && since.elapsed() >= SILENT_AFTER;
            if player.heard {
                self.starts += 1;
                player.started = self.starts;
            }
        }
        self.choose();
    }

    /// Settle the automatic choice: the player that was first heard last of those heard now, else
    /// the one it stands at, unless that one left or turned out silent.
    fn choose(&mut self) {
        let heard = self.offered().filter(|p| p.heard);
        let chosen = heard.max_by_key(|p| p.started).or_else(|| {
            self.offered()
                .find(|p| Some(&p.name) == self.chosen.as_ref() && !p.silent)
        });
        self.chosen = chosen.map(|p| p.name.clone());
    }

    /// The player picked where it is there, else another of the same application's, which gives
    /// itself a new name each time it starts ([`application`]).
    fn preferred(&self) -> Option<&Player> {
        let picked = self.picked.as_ref()?;
        self.offered().find(|p| p.name == *picked).or_else(|| {
            self.offered()
                .find(|p| application(&p.name) == application(picked))
        })
    }

    /// The player an action goes to: the one picked, else the automatic choice. One that is not
    /// offered is never it.
    fn current(&self) -> Option<&Player> {
        self.preferred().or_else(|| {
            let chosen = self.chosen.as_ref()?;
            self.offered().find(|p| p.name == *chosen)
        })
    }

    /// The `media_player` payload as the players stand, the current one's picture being at
    /// `artwork`.
    fn payload(&self, artwork: &Artwork) -> Json {
        let offered: Vec<Json> = self
            .offered()
            .take(OFFERED)
            .map(|p| json!({"id": short_name(&p.name), "name": p.title}))
            .collect();
        let Some(player) = self.current() else {
            return json!({"state": "none", "players": offered});
        };
        let playback = &player.playback;
        json!({
            "players": offered,
            "player": short_name(&player.name),
            "picked": self.preferred().is_some(),
            "state": match playback.status {
                Status::Playing => "playing",
                Status::Paused => "paused",
                Status::Stopped => "stopped",
            },
            "title": playback.title,
            "artist": playback.artist,
            "album": playback.album,
            "can_next": playback.can_next,
            "can_previous": playback.can_previous,
            "can_seek": playback.can_seek && !playback.track.is_empty(),
            "length": playback.length,
            "position": player.position(),
            "rate": playback.rate,
            "shuffle": playback.shuffle,
            "repeat": playback.repeat.map(Repeat::name),
            "volume": playback.volume,
            "artwork": match artwork {
                Artwork::None => Some(""),
                Artwork::Unread | Artwork::Reading => None,
                Artwork::Read(picture) => Some(picture.id.as_str()),
            },
        })
    }
}

/// What the pages are told where there is nothing to pick from either.
fn nothing() -> Json {
    json!({"state": "none", "players": []})
}

/// One stream an application plays now.
#[derive(Clone, Debug, Default)]
pub struct Stream {
    /// The process that plays it, where the sound server knows; a PipeWire client may not say.
    pub pid: Option<u32>,
    /// The names it gives itself.
    pub names: Vec<String>,
}

impl Stream {
    /// Read a stream off the sound server's description of it.
    #[cfg(target_os = "linux")]
    fn of(node: &PulseNode) -> Self {
        let property = |name: &str| node.proplist.get(name).filter(|v| !v.is_empty());
        let names = [
            "application.name",
            "application.id",
            "application.process.binary",
            "pipewire.access.portal.app_id",
        ];
        Self {
            pid: property("application.process.id").and_then(|pid| pid.parse().ok()),
            names: names.into_iter().filter_map(property).cloned().collect(),
        }
    }

    /// Whether a player plays it: by its process, which may be one the player's started, as a
    /// browser's is, else by its name.
    fn is_of(&self, player: &Player) -> bool {
        let process = player.playback.stands_for.or(player.pid);
        if let (Some(pid), Some(process)) = (self.pid, process)
            && descends(pid, process)
        {
            return true;
        }
        let short = short_name(&player.name).split('.').next().unwrap_or("");
        self.names.iter().any(|name| {
            [player.title.as_str(), &player.entry, short]
                .iter()
                .any(|known| !known.is_empty() && name.eq_ignore_ascii_case(known))
        })
    }
}

/// Whether a process is `ancestor` or was started by it, however many processes between.
fn descends(mut pid: u32, ancestor: u32) -> bool {
    // A bound for a table that changes while it is read.
    for _ in 0..64 {
        if pid == ancestor {
            return true;
        }
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            return false;
        };
        let parent = stat
            .rsplit_once(')')
            .and_then(|(_, rest)| rest.split_whitespace().nth(1)?.parse().ok());
        match parent {
            Some(parent) if parent > 1 => pid = parent,
            _ => return false,
        }
    }
    false
}

/// Asks for the streams that play now; None where nobody can say.
pub type Listen = Arc<dyn Fn() -> BoxFuture<'static, Option<Vec<Stream>>> + Send + Sync>;

/// [`Listen`] on the session's sound server.
#[cfg(target_os = "linux")]
pub fn sound_server() -> Listen {
    let control = crate::audio::AudioControl::new("selkies-media");
    let control = Arc::new(tokio::sync::Mutex::new(control));
    Arc::new(move || {
        let control = control.clone();
        Box::pin(async move {
            let streams = control.lock().await.playing().await?;
            Some(streams.iter().map(Stream::of).collect())
        })
    })
}

/// The id a page knows a player by: its bus name without what every player's starts with.
fn short_name(name: &str) -> &str {
    name.strip_prefix(PREFIX).unwrap_or(name)
}

/// The part of a player's name that is its application's: MPRIS has one that may run more than once
/// end its name in `.instance` and what tells them apart, and [`sessions_win`] does the same.
fn application(name: &str) -> &str {
    name.split_once(".instance").map_or(name, |(own, _)| own)
}

/// The current player's picture.
#[derive(Clone, Debug, Default)]
enum Artwork {
    #[default]
    None,
    /// There is one, which no page asked for yet.
    Unread,
    Reading,
    Read(Arc<artwork::Picture>),
}

/// What the dispatcher and a joining page reach the listener through.
struct Shared {
    /// What the pages were told last, and when; None until the listener runs.
    told: Option<(Json, Instant)>,
    presses: Option<mpsc::Sender<Action>>,
    /// Wakes the listener as a page joins.
    joins: Option<mpsc::Sender<()>>,
    /// The picture served.
    picture: Option<Arc<artwork::Picture>>,
}

static SHARED: Mutex<Shared> = Mutex::new(Shared {
    told: None,
    presses: None,
    joins: None,
    picture: None,
});

/// The `media_player` announcement a controller page that connects now needs, where the
/// listener runs, which makes up for what it left while no page was there.
pub fn pending_announcement() -> Option<(String, Json)> {
    let mut shared = SHARED.lock();
    if let Some(joins) = shared.joins.as_mut() {
        // Full, it wakes the listener already.
        let _ = joins.try_send(());
    }
    let (told, at) = shared.told.clone()?;
    drop(shared);
    Some((KIND.to_string(), run_on(told, at.elapsed())))
}

/// `payload` as it stands `elapsed` later: a playing track's position runs on, to its end.
fn run_on(mut payload: Json, elapsed: Duration) -> Json {
    let number = |name: &str| payload[name].as_f64().unwrap_or(0.0);
    if payload["state"] == "playing" {
        let mut position = number("position") + elapsed.as_secs_f64() * number("rate");
        if number("length") > 0.0 {
            position = position.min(number("length"));
        }
        payload["position"] = json!(position);
    }
    payload
}

/// Whether a page told `told` a while ago, `elapsed`, has nothing to learn from `payload`: all
/// but the position is the same, and the position is where the last one told runs on to.
fn known(told: &Json, elapsed: Duration, payload: &Json) -> bool {
    let position = |json: &Json| json["position"].as_f64().unwrap_or(0.0);
    let mut rest = told.clone();
    if let Some(now) = payload.get("position") {
        rest["position"] = now.clone();
    }
    let expected = position(&run_on(told.clone(), elapsed));
    rest == *payload && (expected - position(payload)).abs() < DRIFT
}

/// Have an action done, on the current player where it is one for a player. Returns at once;
/// without a player, or without the listener, nothing happens, nor is a picture read where the
/// operator locked `media_artwork` off.
pub fn press(action: Action) {
    if action == Action::Artwork {
        let setting = crate::settings::settings().media_artwork();
        if !artwork_read(setting.on, setting.locked) {
            return;
        }
    }
    if let Some(presses) = SHARED.lock().presses.as_mut()
        && presses.try_send(action).is_err()
    {
        debug!(target: "media", "Dropped a media action: the player has yet to take the ones before it");
    }
}

/// Whether a picture is read for a page that asks, as `media_artwork` stands: off, it is each
/// page's to turn on, unless the operator locked it.
fn artwork_read(on: bool, locked: bool) -> bool {
    on || !locked
}

/// The route the current player's picture is served on.
pub fn routes() -> Routes {
    Routes::new().get(
        "/api/media/artwork/{id}",
        Access::Controller(Refusal::Text("View-only credentials cannot see what plays")),
        handle_artwork,
    )
}

/// `GET /api/media/artwork/{id}`: the current player's picture, as [`artwork`] made it. Its id
/// is its content's, so a page keeps it for as long as it likes.
async fn handle_artwork(
    _grant: Grant,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Response {
    let picture = SHARED.lock().picture.clone();
    let Some(picture) = picture.filter(|picture| picture.id == id) else {
        return (StatusCode::NOT_FOUND, "No such artwork").into_response();
    };
    (
        [
            (header::CONTENT_TYPE, picture.mime),
            (header::CACHE_CONTROL, "private, max-age=86400, immutable"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        picture.bytes.clone(),
    )
        .into_response()
}

/// Follow the session's players for as long as the server runs. `connect` finds where they are,
/// asked again on each attempt, since a desktop starts its bus after the server; `announce` tells
/// the controller pages a kind and its payload, `pages` is how many there are, and `sounds` says
/// what is heard.
/// Returns at once; the listening runs on a thread of its own, as a source may run its own executor.
pub fn watch<S: Source>(
    runtime: tokio::runtime::Handle,
    connect: impl Fn(&tokio::runtime::Handle) -> Option<S> + Send + 'static,
    sounds: Listen,
    pages: impl Fn() -> usize + Send + 'static,
    announce: impl Fn(&str, Json) + Send + 'static,
) {
    let (presses, mut pressed) = mpsc::channel(PRESSES);
    let (joins, joining) = mpsc::channel(0);
    let mut audience = Audience {
        pages: Box::new(pages),
        joining,
        joined: None,
    };
    {
        let mut shared = SHARED.lock();
        shared.presses = Some(presses);
        shared.joins = Some(joins);
        shared.told = Some((nothing(), Instant::now()));
    }
    let spawned = std::thread::Builder::new()
        .name("media".into())
        .spawn(move || {
            let mut tell = |payload: Json| {
                {
                    let mut shared = SHARED.lock();
                    if let Some((told, at)) = &shared.told
                        && known(told, at.elapsed(), &payload)
                    {
                        return;
                    }
                    shared.told = Some((payload.clone(), Instant::now()));
                }
                announce(KIND, payload);
            };
            let mut players = Players::default();
            let mut retry = RETRY;
            loop {
                if let Some(mut source) = connect(&runtime) {
                    retry = RETRY;
                    match S::run(listen(
                        &runtime,
                        &sounds,
                        &mut source,
                        &mut players,
                        &mut audience,
                        &mut pressed,
                        &mut tell,
                    )) {
                        Ok(()) => debug!(target: "media", "The session's media players ended"),
                        Err(e) => {
                            debug!(target: "media", "The session's media players failed: {e}")
                        }
                    }
                    players.clear();
                    SHARED.lock().picture = None;
                    tell(nothing());
                }
                retry = if audience.joins_within(retry) {
                    RETRY
                } else {
                    longer(retry)
                };
                // A press made while no player could take it is not played back later.
                while let Some(Some(_)) = pressed.next().now_or_never() {}
            }
        });
    if let Err(e) = spawned {
        warn!(target: "media", "The session's media players are not followed: {e}");
    }
}

/// The time to the look after one that came `retry` after the last and found no bus either.
fn longer(retry: Duration) -> Duration {
    (retry * 2).min(RETRY_MOST)
}

/// The pages there are to tell.
struct Audience {
    /// How many are connected.
    pages: Box<dyn Fn() -> usize + Send>,
    /// Wakes the listener as one joins.
    joining: mpsc::Receiver<()>,
    /// When the last one joined.
    joined: Option<Instant>,
}

impl Audience {
    /// Whether anybody is there. A page that joins is told what is pending before its transport
    /// may count it, so it counts here from its joining on.
    fn there(&self) -> bool {
        self.joined.is_some_and(|at| at.elapsed() < JOINING) || (self.pages)() > 0
    }

    /// Wait for a page to join, `most` at the longest; whether one did. Blocking.
    fn joins_within(&mut self, most: Duration) -> bool {
        let until = Instant::now() + most;
        loop {
            if let Some(Some(())) = self.joining.next().now_or_never() {
                self.joined = Some(Instant::now());
                return true;
            }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            std::thread::sleep(left.min(JOINED));
        }
    }
}

/// What woke the listener.
enum Wake {
    /// It is time to see whether the sound server is to be asked.
    Look,
    /// A page joined.
    Joined,
    Changed(Result<Vec<Change>, String>),
    Press(Action),
    /// What reading the picture at this address came to.
    Artwork(Picked, Artwork),
    /// The streams that play, or None where nobody can say.
    Heard(Option<Vec<Stream>>),
}

/// Where a picture is read from. A file's goes with the track too, since a player may write the
/// next track's over it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Picked {
    address: Arc<str>,
    track: String,
}

impl Picked {
    fn of(playback: &Playback) -> Self {
        let file = playback.artwork.starts_with("file:");
        Self {
            address: playback.artwork.clone(),
            track: if file {
                playback.track.clone()
            } else {
                String::new()
            },
        }
    }
}

/// Follow the players of `source`, of which `players` knows none yet, until it ends.
async fn listen<S: Source>(
    runtime: &tokio::runtime::Handle,
    sounds: &Listen,
    source: &mut S,
    players: &mut Players,
    audience: &mut Audience,
    pressed: &mut mpsc::Receiver<Action>,
    tell: &mut impl FnMut(Json),
) -> Result<(), String> {
    let mut stale: HashSet<String> = source.names().into_iter().collect();
    info!(target: "media", "Following the session's media players");
    let (reads, mut read_pictures) = mpsc::unbounded();
    let (hears, mut heard) = mpsc::unbounded();
    let mut listening = false;
    let mut asked: Option<Instant> = None;
    // Whether a page waits to be told what is heard.
    let mut at_once = false;
    let mut picked = Picked::default();
    let mut artwork = Artwork::None;
    let mut reading: Option<tokio::task::JoinHandle<()>> = None;
    loop {
        for name in stale.drain() {
            match source.playback(&name).await {
                Ok(playback) => {
                    if players.update(&name, playback) {
                        players.introduce(&name, source.introduction(&name).await);
                    }
                }
                Err(e) => {
                    debug!(target: "media", "{name} does not say what it plays: {e}");
                    players.remove(&name);
                }
            }
        }
        let wait = players.unheard().filter(|_| !listening).map(|playing| {
            let every = if playing < SILENT_AFTER * 3 {
                LISTEN
            } else {
                LISTEN_SLOW
            };
            if !audience.there() {
                // A connection that drops for a moment leaves nobody there, and comes back untold.
                LISTEN_SLOW
            } else if at_once {
                Duration::ZERO
            } else {
                asked.map_or(Duration::ZERO, |at| every.saturating_sub(at.elapsed()))
            }
        });
        if wait == Some(Duration::ZERO) {
            (listening, at_once, asked) = (true, false, Some(Instant::now()));
            let (hears, streams) = (hears.clone(), sounds());
            runtime.spawn(async move {
                let _ = hears.unbounded_send(streams.await);
            });
        }
        let look = async {
            match wait {
                Some(wait) if !wait.is_zero() => {
                    let timer = {
                        let _context = runtime.enter();
                        tokio::time::sleep(wait)
                    };
                    timer.await;
                }
                _ => std::future::pending().await,
            }
        }
        .fuse();
        futures::pin_mut!(look);
        let wanted = players
            .current()
            .map(|player| Picked::of(&player.playback))
            .unwrap_or_default();
        if wanted != picked {
            if let Some(task) = reading.take() {
                task.abort();
            }
            picked = wanted;
            artwork = if picked.address.is_empty() {
                Artwork::None
            } else {
                Artwork::Unread
            };
        }
        match &artwork {
            Artwork::Read(picture) => SHARED.lock().picture = Some(picture.clone()),
            Artwork::None => SHARED.lock().picture = None,
            // The page shows the last one until this one is there.
            Artwork::Unread | Artwork::Reading => {}
        }
        tell(players.payload(&artwork));

        let wake = {
            let changes = source.changes().fuse();
            futures::pin_mut!(changes);
            futures::select_biased! {
                action = pressed.next() => match action {
                    Some(action) => Wake::Press(action),
                    None => return Ok(()),
                },
                read = read_pictures.next() => match read {
                    Some((from, read)) => Wake::Artwork(from, read),
                    None => return Ok(()),
                },
                streams = heard.next() => match streams {
                    Some(streams) => Wake::Heard(streams),
                    None => return Ok(()),
                },
                () = look => Wake::Look,
                joined = audience.joining.next() => match joined {
                    Some(()) => Wake::Joined,
                    None => return Ok(()),
                },
                changed = changes => match changed {
                    Some(changed) => Wake::Changed(changed),
                    None => return Ok(()),
                },
            }
        };
        match wake {
            Wake::Look => {}
            Wake::Joined => {
                audience.joined = Some(Instant::now());
                at_once = true;
            }
            Wake::Artwork(from, read) => {
                if from == picked {
                    artwork = read;
                }
            }
            Wake::Heard(streams) => {
                listening = false;
                players.hear(streams.as_deref());
            }
            Wake::Press(action) => {
                let mut actions = vec![action];
                while let Some(Some(action)) = pressed.next().now_or_never() {
                    actions.push(action);
                }
                for action in without_overtaken(actions) {
                    if let Action::Pick(id) = action {
                        players.pick(id.as_deref());
                        continue;
                    }
                    if action == Action::Artwork {
                        if matches!(artwork, Artwork::Unread) {
                            artwork = Artwork::Reading;
                            let (from, reads) = (picked.clone(), reads.clone());
                            let picture = source.picture(&from.address);
                            reading = Some(runtime.spawn(async move {
                                let read = match picture.await {
                                    Ok(picture) => Artwork::Read(Arc::new(picture)),
                                    Err(e) => {
                                        debug!(target: "media", "No artwork for the track: {e}");
                                        Artwork::None
                                    }
                                };
                                let _ = reads.unbounded_send((from, read));
                            }));
                        }
                        continue;
                    }
                    let Some(player) = players.current() else {
                        continue;
                    };
                    debug!(target: "media", "{action:?} for {}", player.name);
                    let done = source.call(&player.name, &player.playback, &action);
                    if let Err(e) = done.await {
                        debug!(target: "media", "{} did not take {action:?}: {e}", player.name);
                    }
                }
            }
            Wake::Changed(changes) => {
                for change in changes? {
                    match change {
                        Change::Says(name) => {
                            stale.insert(name);
                        }
                        Change::Jumped(name) => {
                            players.jumped(&name);
                            stale.insert(name);
                        }
                        Change::Gone(name) => {
                            stale.remove(&name);
                            players.remove(&name);
                        }
                    }
                }
            }
        }
    }
}

/// `actions` without the volumes a later one replaces, as a slider sends them while it is
/// dragged.
fn without_overtaken(actions: Vec<Action>) -> Vec<Action> {
    let last = actions
        .iter()
        .rposition(|action| matches!(action, Action::Volume(_)));
    let kept =
        |index: usize, action: &Action| !matches!(action, Action::Volume(_)) || Some(index) == last;
    let numbered = actions.into_iter().enumerate();
    numbered
        .filter(|(index, action)| kept(*index, action))
        .map(|(_, action)| action)
        .collect()
}

#[cfg(test)]
mod tests;
