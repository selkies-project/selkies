/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The players of a Windows session: the media sessions its applications give Windows for its own
//! media controls, which any program of the user may read and drive, from Windows 10 version 1809
//! on. An application's volume is not among what they say.

use std::collections::{HashMap, HashSet};
use std::future::IntoFuture;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use futures::future::BoxFuture;
use log::debug;
use parking_lot::Mutex;
use pixelflux::windows::known;
use tokio::sync::Notify;
use windows::ApplicationModel::AppInfo;
use windows::Foundation::TypedEventHandler;
use windows::Media::Control::{
    GlobalSystemMediaTransportControlsSession as Session,
    GlobalSystemMediaTransportControlsSessionManager as Manager,
    GlobalSystemMediaTransportControlsSessionPlaybackStatus as SessionStatus,
};
use windows::Media::MediaPlaybackAutoRepeatMode as RepeatMode;
use windows::Storage::Streams::{DataReader, IRandomAccessStreamReference};
use windows::core::{AgileReference, HSTRING};

use super::timeline::{Timeline, application_name, names};
use super::{Action, Change, Introduction, Playback, Repeat, Source, Status, TEXT_CHARS, artwork};

/// How long one call to an application may take, for which the listener waits.
const CALL_TIMEOUT: Duration = Duration::from_millis(500);

/// How long an application may take to hand over its picture.
const PICTURE_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a change waits for the ones a track's change brings with it, so they are read and
/// told as one.
const SETTLE: Duration = Duration::from_millis(50);

/// The number of the next track any session plays. One counter for all, so that a session followed
/// anew never gives a picture the address another had.
static TRACKS: AtomicU64 = AtomicU64::new(0);

/// What Windows said since the listener last looked.
#[derive(Default)]
struct Noted {
    /// Sessions came or went.
    sessions: bool,
    changed: HashSet<String>,
}

/// Where Windows' threads leave what they say.
#[derive(Default)]
struct Notes {
    noted: Mutex<Noted>,
    wake: Notify,
}

impl Notes {
    fn note(&self, what: impl FnOnce(&mut Noted)) {
        what(&mut self.noted.lock());
        self.wake.notify_one();
    }
}

/// A session, followed until it is dropped.
struct Followed {
    session: Session,
    /// The number of what it plays, another each time it says that this changed.
    track: Arc<AtomicU64>,
    /// The tokens of the handlers: of what it plays, how, and where it is in it.
    handlers: [Option<i64>; 3],
}

impl Followed {
    fn new(session: Session, name: &str, notes: &Arc<Notes>) -> Self {
        let next = || TRACKS.fetch_add(1, Ordering::Relaxed);
        let track = Arc::new(AtomicU64::new(next()));
        let tell = |track: Option<Arc<AtomicU64>>| {
            let (notes, name) = (notes.clone(), name.to_string());
            move || {
                if let Some(track) = &track {
                    track.store(next(), Ordering::Relaxed);
                }
                notes.note(|noted| {
                    noted.changed.insert(name.clone());
                });
            }
        };
        let (plays, how, place) = (tell(Some(track.clone())), tell(None), tell(None));
        let plays = TypedEventHandler::new(move |_, _| {
            plays();
            Ok(())
        });
        let how = TypedEventHandler::new(move |_, _| {
            how();
            Ok(())
        });
        let place = TypedEventHandler::new(move |_, _| {
            place();
            Ok(())
        });
        let handlers = [
            session.MediaPropertiesChanged(&plays).ok(),
            session.PlaybackInfoChanged(&how).ok(),
            session.TimelinePropertiesChanged(&place).ok(),
        ];
        Self {
            session,
            track,
            handlers,
        }
    }

    fn timeline(&self) -> windows::core::Result<Timeline> {
        let line = self.session.GetTimelineProperties()?;
        Ok(Timeline {
            start: line.StartTime()?.Duration,
            end: line.EndTime()?.Duration,
            position: line.Position()?.Duration,
            updated: line.LastUpdatedTime()?.UniversalTime,
        })
    }
}

impl Drop for Followed {
    fn drop(&mut self) {
        let [plays, how, place] = self.handlers;
        // An application that ended has no handler left to take away.
        let _ = plays.map(|token| self.session.RemoveMediaPropertiesChanged(token));
        let _ = how.map(|token| self.session.RemovePlaybackInfoChanged(token));
        let _ = place.map(|token| self.session.RemoveTimelinePropertiesChanged(token));
    }
}

/// A picture an application offers, and the address the pages' side knows it by.
type Offered = (String, AgileReference<IRandomAccessStreamReference>);

/// The media sessions of the signed-in user.
pub struct Sessions {
    runtime: tokio::runtime::Handle,
    manager: Manager,
    notes: Arc<Notes>,
    handler: Option<i64>,
    followed: HashMap<String, Followed>,
    /// The picture each player offered last.
    pictures: Mutex<HashMap<String, Offered>>,
}

/// The sessions for [`super::watch`], where this Windows has them.
pub fn connect(runtime: &tokio::runtime::Handle) -> Option<Sessions> {
    if !known::<Manager>() {
        debug!(target: "media", "This Windows has no media sessions.");
        return None;
    }
    let open = async {
        let manager = within(runtime, CALL_TIMEOUT, Manager::RequestAsync()).await?;
        Ok::<_, String>(Sessions::of(runtime.clone(), manager))
    };
    futures::executor::block_on(open)
        .inspect_err(|e| debug!(target: "media", "Windows shows no media sessions: {e}"))
        .ok()
}

/// What an operation of Windows' comes to, if it does in time.
async fn within<T, O>(
    runtime: &tokio::runtime::Handle,
    time: Duration,
    operation: windows::core::Result<O>,
) -> Result<T, String>
where
    O: IntoFuture<Output = windows::core::Result<T>>,
{
    let operation = operation.map_err(|e| e.to_string())?;
    let timed = {
        let _context = runtime.enter();
        tokio::time::timeout(time, operation.into_future())
    };
    let done = timed.await.map_err(|_| "no answer in time")?;
    done.map_err(|e| e.to_string())
}

impl Sessions {
    fn of(runtime: tokio::runtime::Handle, manager: Manager) -> Self {
        let notes = Arc::<Notes>::default();
        let sink = notes.clone();
        let changed = TypedEventHandler::new(move |_, _| {
            sink.note(|noted| noted.sessions = true);
            Ok(())
        });
        let handler = manager.SessionsChanged(&changed).ok();
        let mut sessions = Self {
            runtime,
            manager,
            notes,
            handler,
            followed: HashMap::new(),
            pictures: Mutex::default(),
        };
        sessions.follow();
        sessions
    }

    /// Follow the sessions there are now, each anew, since nothing tells two of one application
    /// apart from one time to the next.
    fn follow(&mut self) {
        let listed: Vec<(String, Session)> = match self.manager.GetSessions() {
            Ok(sessions) => sessions
                .into_iter()
                .filter_map(|s| Some((s.SourceAppUserModelId().ok()?.to_string(), s)))
                .collect(),
            Err(e) => {
                debug!(target: "media", "Windows does not list its media sessions: {e}");
                Vec::new()
            }
        };
        let (ids, sessions): (Vec<_>, Vec<_>) = listed.into_iter().unzip();
        let follow = |(name, session): (String, Session)| {
            let followed = Followed::new(session, &name, &self.notes);
            (name, followed)
        };
        self.followed = names(&ids).into_iter().zip(sessions).map(follow).collect();
        let followed = &self.followed;
        self.pictures
            .lock()
            .retain(|name, _| followed.contains_key(name));
    }

    fn player(&self, name: &str) -> Result<&Followed, String> {
        self.followed.get(name).ok_or_else(|| "it is gone".into())
    }
}

impl Drop for Sessions {
    fn drop(&mut self) {
        let _ = self
            .handler
            .map(|token| self.manager.RemoveSessionsChanged(token));
    }
}

impl Source for Sessions {
    fn run<T>(listener: impl Future<Output = T>) -> T {
        futures::executor::block_on(listener)
    }

    fn names(&self) -> Vec<String> {
        self.followed.keys().cloned().collect()
    }

    async fn changes(&mut self) -> Option<Result<Vec<Change>, String>> {
        self.notes.wake.notified().await;
        // This thread serves the listener alone, and Windows says what it does on its own.
        std::thread::sleep(SETTLE);
        let noted = std::mem::take(&mut *self.notes.noted.lock());
        let mut changes = Vec::new();
        if noted.sessions {
            let before = self.names();
            self.follow();
            let gone = before
                .into_iter()
                .filter(|n| !self.followed.contains_key(n));
            changes.extend(gone.map(Change::Gone));
            changes.extend(self.names().into_iter().map(Change::Says));
        } else {
            let there = |name: &String| self.followed.contains_key(name);
            changes.extend(noted.changed.into_iter().filter(there).map(Change::Says));
        }
        Some(Ok(changes))
    }

    async fn playback(&self, name: &str) -> Result<Playback, String> {
        let player = self.player(name)?;
        // Counted before it is read, so a track that comes meanwhile is another.
        let track = player.track.load(Ordering::Relaxed);
        let asked = player.session.TryGetMediaPropertiesAsync();
        let media = within(&self.runtime, CALL_TIMEOUT, asked).await?;
        let address = format!("{name}/{track}");
        let picture = media.Thumbnail().and_then(|p| AgileReference::new(&p)).ok();
        let artwork: Arc<str> = if picture.is_some() {
            Arc::from(address.as_str())
        } else {
            Arc::default()
        };
        let mut pictures = self.pictures.lock();
        match picture {
            Some(picture) => pictures.insert(name.to_string(), (address, picture)),
            None => pictures.remove(name),
        };
        drop(pictures);
        let text = |text: windows::core::Result<HSTRING>| {
            let text = text.unwrap_or_default().to_string();
            text.chars().take(TEXT_CHARS).collect::<String>()
        };
        let read = || -> windows::core::Result<Playback> {
            let info = player.session.GetPlaybackInfo()?;
            let can = info.Controls()?;
            let status = match info.PlaybackStatus()? {
                SessionStatus::Playing => Status::Playing,
                SessionStatus::Closed | SessionStatus::Stopped => Status::Stopped,
                // Opened, or between two tracks.
                _ => Status::Paused,
            };
            let rate = info.PlaybackRate().and_then(|rate| rate.Value()).ok();
            let rate = rate.filter(|r| r.is_finite() && *r > 0.0).unwrap_or(1.0);
            let line = player.timeline().unwrap_or_default();
            let runs = (status == Status::Playing).then_some(rate);
            let plays = can.IsPlayEnabled()? || can.IsPlayPauseToggleEnabled()?;
            Ok(Playback {
                status,
                title: text(media.Title()),
                artist: text(media.Artist()),
                album: text(media.AlbumTitle()),
                can_next: can.IsNextEnabled()?,
                can_previous: can.IsPreviousEnabled()?,
                controllable: plays || (status != Status::Stopped && can.IsPauseEnabled()?),
                can_seek: can.IsPlaybackPositionEnabled()?,
                track: track.to_string(),
                length: line.length(),
                position: line.position(SystemTime::now(), runs),
                rate,
                shuffle: if can.IsShuffleEnabled()? {
                    info.IsShuffleActive().and_then(|on| on.Value()).ok()
                } else {
                    None
                },
                repeat: if can.IsRepeatEnabled()? {
                    let mode = info.AutoRepeatMode().and_then(|mode| mode.Value());
                    mode.ok().map(|mode| match mode {
                        RepeatMode::Track => Repeat::Track,
                        RepeatMode::List => Repeat::Playlist,
                        _ => Repeat::None,
                    })
                } else {
                    None
                },
                volume: None,
                artwork,
                stands_for: None,
            })
        };
        read().map_err(|e| e.to_string())
    }

    async fn introduction(&self, name: &str) -> Introduction {
        let id = super::application(name);
        // Windows has it for an application with a place in the Start menu, from version 2004 on.
        let told = known::<AppInfo>()
            .then(|| AppInfo::GetFromAppUserModelId(&HSTRING::from(id)))
            .and_then(|app| app.and_then(|app| app.DisplayInfo()?.DisplayName()).ok())
            .map(|title| title.to_string())
            .filter(|title| !title.is_empty());
        Introduction {
            title: Some(told.unwrap_or_else(|| application_name(id).to_string())),
            ..Introduction::default()
        }
    }

    async fn call(&self, name: &str, playback: &Playback, action: &Action) -> Result<(), String> {
        let player = self.player(name)?;
        let session = &player.session;
        let asked = match action {
            Action::Play => session.TryPlayAsync(),
            Action::Pause => session.TryPauseAsync(),
            Action::Stop => session.TryStopAsync(),
            Action::Next => session.TrySkipNextAsync(),
            Action::Previous => session.TrySkipPreviousAsync(),
            Action::Seek(place) => {
                if player.track.load(Ordering::Relaxed).to_string() != playback.track {
                    return Err("it is at another track".into());
                }
                let line = player.timeline().map_err(|e| e.to_string())?;
                session.TryChangePlaybackPositionAsync(line.at(*place))
            }
            Action::Shuffle(on) => session.TryChangeShuffleActiveAsync(*on),
            Action::Repeat(repeat) => session.TryChangeAutoRepeatModeAsync(match repeat {
                Repeat::None => RepeatMode::None,
                Repeat::Track => RepeatMode::Track,
                Repeat::Playlist => RepeatMode::List,
            }),
            Action::Volume(_) | Action::Pick(_) | Action::Artwork => {
                return Err("Windows has no such control".into());
            }
        };
        if within(&self.runtime, CALL_TIMEOUT, asked).await? {
            Ok(())
        } else {
            Err("the application refused".into())
        }
    }

    fn picture(&self, address: &str) -> BoxFuture<'static, Result<artwork::Picture, String>> {
        let runtime = self.runtime.clone();
        let mut offered = self.pictures.lock();
        let offered = offered.values_mut().find(|(at, _)| at == address);
        let picture = offered.map(|(_, picture)| picture.clone());
        Box::pin(async move {
            let picture = picture.ok_or("it is gone")?;
            // Windows' objects stay on the one thread that reads them, and one that hangs holds no
            // more than that.
            let read = artwork::one_at_a_time(&artwork::READING, move || {
                futures::executor::block_on(bytes(&runtime, &picture))
            });
            let read = read.await??;
            artwork::render_bytes(read.into()).await
        })
    }
}

/// The bytes of a picture an application offers, up to [`artwork::MAX_BYTES`].
async fn bytes(
    runtime: &tokio::runtime::Handle,
    picture: &AgileReference<IRandomAccessStreamReference>,
) -> Result<Vec<u8>, String> {
    let said = |e: windows::core::Error| e.to_string();
    let opened = picture.resolve().and_then(|p| p.OpenReadAsync());
    let stream = within(runtime, PICTURE_TIMEOUT, opened).await?;
    let size = usize::try_from(stream.Size().map_err(said)?).unwrap_or(usize::MAX);
    if size > artwork::MAX_BYTES {
        return Err("it is too large".into());
    }
    let input = stream.GetInputStreamAt(0).map_err(said)?;
    let reader = DataReader::CreateDataReader(&input).map_err(said)?;
    let count = u32::try_from(size).map_err(|e| e.to_string())?;
    let loaded = within(runtime, PICTURE_TIMEOUT, reader.LoadAsync(count)).await?;
    let mut data = vec![
        0;
        usize::try_from(loaded)
            .map_err(|e| e.to_string())?
            .min(size)
    ];
    reader.ReadBytes(&mut data).map_err(said)?;
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Windows without media sessions, as a server edition may be, is no error, and one with them
    /// tells of each by a name of its own.
    #[test]
    fn the_sessions_there_are_can_be_read_or_are_none() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let Some(sessions) = connect(runtime.handle()) else {
            return;
        };
        for name in sessions.names() {
            let read = futures::executor::block_on(sessions.playback(&name));
            assert!(read.is_ok(), "{name}: {read:?}");
            let who = futures::executor::block_on(sessions.introduction(&name));
            assert!(who.title.is_some_and(|title| !title.is_empty()));
        }
    }
}
