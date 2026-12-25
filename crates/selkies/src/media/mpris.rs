/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The players on the session bus, read off MPRIS, the interface desktop players (Spotify, VLC, the
//! browsers) put there: every `org.mpris.MediaPlayer2.*` name is followed. `playerctld` is left
//! out, since it repeats the others.

use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;

use futures::future::BoxFuture;
use futures::stream::BoxStream;
use futures::{FutureExt, StreamExt};
use log::{debug, info};
use zbus::message::Type as MessageType;
use zbus::{Connection, MatchRule, Message, MessageStream, OwnedVariant, Variant};

use super::{
    Action, Change, Introduction, PREFIX, Playback, Repeat, Source, Status, TEXT_CHARS, artwork,
};

const NAMESPACE: &str = "org.mpris.MediaPlayer2";
pub(super) const PLAYERCTLD: &str = "org.mpris.MediaPlayer2.playerctld";
pub(super) const PATH: &str = "/org/mpris/MediaPlayer2";
const ROOT: &str = "org.mpris.MediaPlayer2";
const PLAYER: &str = "org.mpris.MediaPlayer2.Player";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
const DBUS: &str = "org.freedesktop.DBus";
const DBUS_PATH: &str = "/org/freedesktop/DBus";

/// How long one call to a player may take. The listener waits for it, so a player that hangs
/// holds the others back by as much for each call, and is forgotten until it signals again where
/// it does not say what it plays.
const CALL_TIMEOUT: Duration = Duration::from_millis(500);

/// How long a change waits for the ones a track's change brings with it, so they are read and
/// told as one.
const SETTLE: Duration = Duration::from_millis(50);

/// How many signals wait to be read.
const QUEUE: usize = 256;

/// The longest address of a picture followed: one that holds the picture itself is as long as
/// [`artwork`] reads, in base64.
const ADDRESS_BYTES: usize = 14 * 1024 * 1024;

impl Repeat {
    /// The name MPRIS uses.
    fn status(self) -> &'static str {
        match self {
            Self::None => "None",
            Self::Track => "Track",
            Self::Playlist => "Playlist",
        }
    }
}

/// A session bus and the players on it.
pub struct Bus {
    conn: Connection,
    signals: BoxStream<'static, zbus::Result<Message>>,
    /// The connection that holds each player's name.
    owners: HashMap<String, String>,
}

/// A [`Bus`] for [`super::watch`], at the address `session_bus` finds.
pub fn connect<F>(
    session_bus: impl Fn() -> F + Send + 'static,
) -> impl Fn(&tokio::runtime::Handle) -> Option<Bus> + Send + 'static
where
    F: Future<Output = Option<String>>,
{
    move |runtime| {
        let address = runtime.block_on(session_bus())?;
        zbus::block_on(Bus::open(&address))
            .inspect_err(|e| debug!(target: "media", "The session bus failed: {e}"))
            .ok()
    }
}

impl Bus {
    /// Connect to the bus at `address` and see who plays on it.
    pub(super) async fn open(address: &str) -> zbus::Result<Self> {
        let conn = zbus::connection::Builder::address(address)
            .method_timeout(CALL_TIMEOUT)
            .build()
            .await?;
        let queue = NonZeroUsize::new(QUEUE);
        // Listened for before the names are read, so a player that starts meanwhile is not missed.
        let names = MatchRule::builder()
            .msg_type(MessageType::Signal)
            .sender(DBUS)
            .interface(DBUS)
            .member("NameOwnerChanged")
            .arg0ns(NAMESPACE)
            .build()?;
        let changes = MatchRule::builder()
            .msg_type(MessageType::Signal)
            .interface(PROPERTIES)
            .member("PropertiesChanged")
            .path(PATH)
            .arg(0, PLAYER)
            .build()?;
        let names = MessageStream::for_match_rule(names, &conn, queue).await?;
        let changes = MessageStream::for_match_rule(changes, &conn, queue).await?;
        let seeks = MatchRule::builder()
            .msg_type(MessageType::Signal)
            .interface(PLAYER)
            .member("Seeked")
            .path(PATH)
            .build()?;
        let seeks = MessageStream::for_match_rule(seeks, &conn, queue).await?;
        let signals = futures::stream::select(names, futures::stream::select(changes, seeks));

        let mut owners: HashMap<String, String> = HashMap::new();
        let reply = conn
            .call_method(Some(DBUS), DBUS_PATH, Some(DBUS), "ListNames", &())
            .await?;
        let listed: Vec<String> = reply.body().deserialize()?;
        for name in listed.into_iter().filter(|n| followed(n)) {
            if let Ok(reply) = conn
                .call_method(Some(DBUS), DBUS_PATH, Some(DBUS), "GetNameOwner", &(&name,))
                .await
            {
                owners.insert(name, reply.body().deserialize()?);
            }
        }
        info!(target: "media", "Following the session's media players");
        Ok(Self {
            conn,
            signals: signals.boxed(),
            owners,
        })
    }

    /// Take one signal: a player's name changing hands, or a player's properties changing or its
    /// position jumping, which has it read again.
    fn take(&mut self, message: &Message, changes: &mut Vec<Change>) {
        let header = message.header();
        if header.member().is_some_and(|m| m == "NameOwnerChanged") {
            let Ok((name, _old, new)) = message.body().deserialize::<(String, String, String)>()
            else {
                return;
            };
            if !followed(&name) {
                return;
            }
            if new.is_empty() {
                self.owners.remove(&name);
                changes.push(Change::Gone(name));
            } else {
                self.owners.insert(name.clone(), new);
                changes.push(Change::Says(name));
            }
        } else if let Some(sender) = header.sender() {
            let change = if header.member().is_some_and(|m| m == "Seeked") {
                Change::Jumped
            } else {
                Change::Says
            };
            let its = self.owners.iter();
            let its = its.filter(|(_, owner)| *owner == sender.as_str());
            changes.extend(its.map(|(name, _)| change(name.clone())));
        }
    }

    /// The process that holds a name on the bus.
    async fn process(&self, name: &str) -> Option<u32> {
        let method = "GetConnectionUnixProcessID";
        let reply = self
            .conn
            .call_method(Some(DBUS), DBUS_PATH, Some(DBUS), method, &(name,))
            .await
            .ok()?;
        reply.body().deserialize().ok()
    }

    /// A text a player says of itself, where it does: its `Identity`, or its `DesktopEntry`.
    async fn root_text(&self, name: &str, property: &str) -> Option<String> {
        let body = (ROOT, property);
        let reply = self
            .conn
            .call_method(Some(name), PATH, Some(PROPERTIES), "Get", &body)
            .await
            .ok()?;
        let value: OwnedVariant = reply.body().deserialize().ok()?;
        Some(words(&value)).filter(|text| !text.is_empty())
    }
}

impl Source for Bus {
    fn run<T>(listener: impl Future<Output = T>) -> T {
        zbus::block_on(listener)
    }

    fn names(&self) -> Vec<String> {
        self.owners.keys().cloned().collect()
    }

    async fn changes(&mut self) -> Option<Result<Vec<Change>, String>> {
        let mut signal = self.signals.next().await?;
        // This thread serves the listener alone, and zbus reads on its own.
        std::thread::sleep(SETTLE);
        let mut changes = Vec::new();
        loop {
            match signal {
                Ok(signal) => self.take(&signal, &mut changes),
                Err(e) => return Some(Err(e.to_string())),
            }
            match self.signals.next().now_or_never() {
                Some(Some(next)) => signal = next,
                _ => return Some(Ok(changes)),
            }
        }
    }

    async fn playback(&self, name: &str) -> Result<Playback, String> {
        let asked = self
            .conn
            .call_method(Some(name), PATH, Some(PROPERTIES), "GetAll", &(PLAYER,));
        let reply = asked.await.map_err(|e| e.to_string())?;
        let properties = reply.body().deserialize().map_err(|e| e.to_string())?;
        Ok(read(&properties))
    }

    async fn introduction(&self, name: &str) -> Introduction {
        Introduction {
            title: self.root_text(name, "Identity").await,
            entry: self.root_text(name, "DesktopEntry").await,
            pid: self.process(name).await,
        }
    }

    async fn call(&self, name: &str, playback: &Playback, action: &Action) -> Result<(), String> {
        let done = call(&self.conn, name, playback, action);
        done.await.map_err(|e| e.to_string())
    }

    fn picture(&self, address: &str) -> BoxFuture<'static, Result<artwork::Picture, String>> {
        let address = address.to_string();
        Box::pin(async move { artwork::load(&address).await })
    }
}

/// Call an action on a player. A seek names the track last read, so one the player gets after it
/// went to another moves nothing, and stays within its length, past which a player ignores it.
async fn call(
    conn: &Connection,
    name: &str,
    playback: &Playback,
    action: &Action,
) -> zbus::Result<()> {
    let name = Some(name);
    let method = |method: &'static str| conn.call_method(name, PATH, Some(PLAYER), method, &());
    let set = async |property: &str, value: Variant<'_>| {
        let body = (PLAYER, property, value);
        conn.call_method(name, PATH, Some(PROPERTIES), "Set", &body)
            .await
    };
    match action {
        Action::Play => method("Play").await?,
        Action::Pause => method("Pause").await?,
        Action::Stop => method("Stop").await?,
        Action::Next => method("Next").await?,
        Action::Previous => method("Previous").await?,
        Action::Seek(place) => {
            let track = zbus::ObjectPath::try_from(playback.track.as_str())?;
            let place = if playback.length > 0.0 {
                (*place).min(Duration::from_secs_f64(playback.length))
            } else {
                *place
            };
            let micros = i64::try_from(place.as_micros()).unwrap_or(i64::MAX);
            conn.call_method(name, PATH, Some(PLAYER), "SetPosition", &(track, micros))
                .await?
        }
        Action::Shuffle(on) => set("Shuffle", (*on).into()).await?,
        Action::Repeat(repeat) => set("LoopStatus", repeat.status().into()).await?,
        Action::Volume(volume) => set("Volume", (*volume).into()).await?,
        Action::Pick(_) | Action::Artwork => return Ok(()),
    };
    Ok(())
}

/// Whether a bus name is a player to follow.
pub(super) fn followed(name: &str) -> bool {
    name.starts_with(PREFIX) && name != PLAYERCTLD
}

/// Read the player's properties; one it leaves out, or gives another type, counts as unset.
pub(super) fn read(properties: &HashMap<String, OwnedVariant>) -> Playback {
    let flag = |name: &str| {
        matches!(
            properties.get(name).map(|v| &**v),
            Some(Variant::Bool(true))
        )
    };
    let status = match properties.get("PlaybackStatus").map(|v| &**v) {
        Some(Variant::Str(s)) if s.as_str() == "Playing" => Status::Playing,
        Some(Variant::Str(s)) if s.as_str() == "Paused" => Status::Paused,
        _ => Status::Stopped,
    };
    let metadata: HashMap<String, OwnedVariant> = properties
        .get("Metadata")
        .and_then(|v| v.try_clone().ok())
        .and_then(|v| v.try_into().ok())
        .unwrap_or_default();
    let text = |name: &str| metadata.get(name).map_or_else(String::new, |v| words(v));
    Playback {
        status,
        title: text("xesam:title"),
        artist: text("xesam:artist"),
        album: text("xesam:album"),
        can_next: flag("CanGoNext"),
        can_previous: flag("CanGoPrevious"),
        controllable: flag("CanControl") && (status != Status::Stopped || flag("CanPlay")),
        can_seek: flag("CanSeek"),
        track: match metadata.get("mpris:trackid").map(|v| &**v) {
            Some(Variant::ObjectPath(path)) => path.to_string(),
            // Some players send the path as a string.
            Some(Variant::Str(path)) => path.to_string(),
            _ => String::new(),
        },
        length: metadata.get("mpris:length").map_or(0.0, |v| seconds(v)),
        position: properties.get("Position").map_or(0.0, |v| seconds(v)),
        rate: match properties.get("Rate").map(|v| &**v) {
            Some(Variant::F64(rate)) if rate.is_finite() && *rate > 0.0 => *rate,
            _ => 1.0,
        },
        shuffle: match properties.get("Shuffle").map(|v| &**v) {
            Some(Variant::Bool(on)) => Some(*on),
            _ => None,
        },
        repeat: match properties.get("LoopStatus").map(|v| &**v) {
            Some(Variant::Str(status)) => Repeat::ALL
                .into_iter()
                .find(|repeat| repeat.status() == status.as_str()),
            _ => None,
        },
        // A player may go above its full volume; a page's slider does not.
        volume: match properties.get("Volume").map(|v| &**v) {
            Some(Variant::F64(volume)) if volume.is_finite() => Some(volume.clamp(0.0, 1.0)),
            _ => None,
        },
        artwork: match metadata.get("mpris:artUrl").map(|v| &**v) {
            Some(Variant::Str(address)) if address.len() <= ADDRESS_BYTES => {
                Arc::from(address.as_str())
            }
            _ => Arc::default(),
        },
        stands_for: match metadata.get("kde:pid").map(|v| &**v) {
            Some(Variant::U32(pid)) => Some(*pid),
            Some(Variant::I32(pid)) => u32::try_from(*pid).ok(),
            Some(Variant::I64(pid)) => u32::try_from(*pid).ok(),
            _ => None,
        },
    }
}

/// A count of microseconds in seconds, 0 for a negative one or another type; players send it
/// signed, as MPRIS has it, or unsigned.
fn seconds(value: &Variant<'_>) -> f64 {
    let micros = match value {
        Variant::I64(v) => u64::try_from(*v).unwrap_or(0),
        Variant::U64(v) => *v,
        _ => 0,
    };
    Duration::from_micros(micros).as_secs_f64()
}

/// A metadata value as text: a string, or a list of them joined, up to [`TEXT_CHARS`].
pub(super) fn words(value: &Variant<'_>) -> String {
    let text = match value {
        Variant::Str(s) => s.to_string(),
        Variant::Array(items) => items
            .iter()
            .filter_map(|item| match item {
                Variant::Str(s) => Some(s.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join(", "),
        _ => String::new(),
    };
    text.chars().take(TEXT_CHARS).collect()
}
