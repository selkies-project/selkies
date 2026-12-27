/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! What a desktop's own system does for the window: it picks files, says how its user asked it to
//! go easy on them, shows what plays in the session among its media controls and passes on its
//! media keys, and carries a screen reader ([`crate::voice`]).

use std::path::Path;
use std::pin::Pin;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

use mundy::{Interest, Preferences, Subscription};
use selkies_ui::contract::UiCommand;
use selkies_ui::state::{FilePrompt, MediaPlayerInfo};
use serde_json::{Value, json};
use souvlaki::{
    MediaControlEvent, MediaControls, MediaMetadata, MediaPlayback, MediaPosition, PlatformConfig,
    SeekDirection,
};
use tokio::runtime::Runtime;
use winit::event_loop::EventLoopProxy;
use winit::window::Window;

use crate::picked::PickedFile;
pub use crate::voice::Voice;

/// What files are picked for.
pub enum Wanted {
    /// To go into this folder of the session.
    Folder(String),
    /// For an application's dialog.
    Dialog(FilePrompt),
    /// To open in the workspace, one alone.
    ToOpen,
}

/// What was picked, and for what.
type Picked = (Wanted, Vec<PickedFile>);

/// A dialog the user has not answered yet.
type Picking = Pin<Box<dyn Future<Output = Vec<PickedFile>> + Send>>;

/// The system's own dialogs for files.
pub struct Picker {
    tx: Sender<Picked>,
    rx: Receiver<Picked>,
    wake: EventLoopProxy<()>,
}

impl Picker {
    /// A picker that wakes the window's loop once the user has picked.
    pub fn new(wake: EventLoopProxy<()>) -> Self {
        let (tx, rx) = channel();
        Self { tx, rx, wake }
    }

    /// Asks the user for files, or for a place to save one, in a dialog with this title.
    pub fn ask(&self, wanted: Wanted, title: &str, window: Option<&Window>, runtime: &Runtime) {
        let mut dialog = rfd::AsyncFileDialog::new().set_title(title);
        if let Some(window) = window {
            dialog = dialog.set_parent(window);
        }
        let one = |file: rfd::FileHandle| PickedFile::At(file.path().to_owned());
        // The dialog is made here, on the thread of the windows, and waited for elsewhere.
        let picking: Picking = match &wanted {
            Wanted::Dialog(asked) if asked.save => {
                let place = dialog.set_file_name(&asked.name).save_file();
                Box::pin(async move { place.await.map(one).into_iter().collect() })
            }
            Wanted::Dialog(asked) if asked.directory => {
                let folder = dialog.pick_folder();
                Box::pin(async move { folder.await.map(one).into_iter().collect() })
            }
            Wanted::Dialog(FilePrompt {
                multiple: false, ..
            })
            | Wanted::ToOpen => {
                let file = dialog.pick_file();
                Box::pin(async move { file.await.map(one).into_iter().collect() })
            }
            Wanted::Dialog(_) | Wanted::Folder(_) => {
                let files = dialog.pick_files();
                Box::pin(async move { files.await.into_iter().flatten().map(one).collect() })
            }
        };
        let (tx, wake) = (self.tx.clone(), self.wake.clone());
        runtime.spawn(async move {
            let _ = tx.send((wanted, picking.await));
            let _ = wake.send_event(());
        });
    }

    /// What was picked since the last time.
    pub fn take(&self) -> Option<Picked> {
        self.rx.try_recv().ok()
    }
}

/// How the user asked the system to go easy on them.
#[derive(Clone, Copy, Debug)]
pub struct Wish {
    /// Whether nothing is to move that need not.
    pub less_motion: bool,
    /// Whether there is to be more contrast.
    pub more_contrast: bool,
    /// Whether less is to be seen through.
    pub less_glass: bool,
}

/// Hears of these wishes as they change.
pub struct Wishes {
    rx: Receiver<Wish>,
    /// Keeps them coming.
    _asking: Subscription,
}

impl Wishes {
    /// Starts asking, and wakes the window's loop with every answer.
    pub fn new(wake: EventLoopProxy<()>) -> Self {
        let (tx, rx) = channel();
        let what = Interest::ReducedMotion | Interest::Contrast | Interest::ReducedTransparency;
        let asking = Preferences::subscribe(what, move |now| {
            let _ = tx.send(Wish {
                less_motion: now.reduced_motion.is_reduce(),
                more_contrast: now.contrast.is_more(),
                less_glass: now.reduced_transparency.is_reduce(),
            });
            let _ = wake.send_event(());
        });
        Self {
            rx,
            _asking: asking,
        }
    }

    /// The last ones, where they changed.
    pub fn take(&self) -> Option<Wish> {
        self.rx.try_iter().last()
    }
}

/// The session's player among the system's media controls, whose keys then work it.
pub struct MediaKeys {
    tx: Sender<MediaControlEvent>,
    rx: Receiver<MediaControlEvent>,
    wake: EventLoopProxy<()>,
    controls: Option<MediaControls>,
    shown: Option<MediaPlayerInfo>,
    /// When it was told of, from where its track has run on.
    since: Instant,
}

impl MediaKeys {
    /// Shows nothing yet, and wakes the window's loop with every key.
    pub fn new(wake: EventLoopProxy<()>) -> Self {
        let (tx, rx) = channel();
        Self {
            tx,
            rx,
            wake,
            controls: None,
            shown: None,
            since: Instant::now(),
        }
    }

    /// Shows a player with the picture of its track, or takes the last one away. The keys are the client's only as long as it
    /// shows one, so without a player they are whose they were before.
    pub fn show(&mut self, player: Option<&MediaPlayerInfo>, window: Option<&Window>) {
        if self.shown.as_ref() == player {
            return;
        }
        let before = self.shown.take();
        self.shown = player.cloned();
        let Some(player) = player else {
            self.controls = None;
            return;
        };
        let had = before.as_ref().map(|one| one.artwork.clone());
        let had = had.unwrap_or_default();
        // Where only the picture is new, the track has run on since the player was told of.
        let same = before.is_some_and(|mut one| {
            player.artwork.clone_into(&mut one.artwork);
            one == *player
        });
        if !same {
            self.since = Instant::now();
        }
        // Windows keeps the last picture for a track that has none.
        if cfg!(windows) && !had.is_empty() && player.artwork.is_empty() {
            self.controls = None;
        }
        if self.controls.is_none() {
            self.controls = self.join(window);
        }
        let Some(controls) = &mut self.controls else {
            return;
        };
        let words = |text: &'_ str| (!text.is_empty()).then(|| selkies_ui::tree::clean(text));
        let (title, artist, album) = (
            words(&player.title),
            words(&player.artist),
            words(&player.album),
        );
        let artwork = address(&player.artwork);
        let length = seconds(player.length_secs).filter(|length| !length.is_zero());
        let ran = if player.state == "playing" {
            self.since.elapsed().as_secs_f32()
        } else {
            0.0
        };
        let progress = seconds(player.position_secs + ran).map(MediaPosition);
        let playback = match player.state.as_str() {
            "playing" => MediaPlayback::Playing { progress },
            "paused" => MediaPlayback::Paused { progress },
            _ => MediaPlayback::Stopped,
        };
        let told = controls
            .set_metadata(MediaMetadata {
                title: title.as_deref(),
                artist: artist.as_deref(),
                album: album.as_deref(),
                cover_url: artwork.as_deref(),
                duration: length,
            })
            .and_then(|()| controls.set_playback(playback));
        if let Err(err) = told {
            log::warn!(target: "media", "the system's media controls do not take what plays: {err:?}");
        }
    }

    /// Joins the system's media controls.
    fn join(&self, window: Option<&Window>) -> Option<MediaControls> {
        let config = PlatformConfig {
            display_name: "Selkies",
            dbus_name: "selkies_client",
            hwnd: handle_of(window),
        };
        let (tx, wake) = (self.tx.clone(), self.wake.clone());
        let joined = MediaControls::new(config).and_then(|mut controls| {
            controls.attach(move |event| {
                let _ = tx.send(event);
                let _ = wake.send_event(());
            })?;
            Ok(controls)
        });
        joined
            .inspect_err(|err| log::warn!(target: "media", "no media keys: {err:?}"))
            .ok()
    }

    /// What the keys asked of the player since the last time.
    pub fn take(&self) -> Vec<UiCommand> {
        let Some(mut player) = self.shown.clone() else {
            return Vec::new();
        };
        if player.state == "playing" {
            player.position_secs += self.since.elapsed().as_secs_f32();
        }
        let asked = self.rx.try_iter();
        asked.filter_map(|event| command(&event, &player)).collect()
    }
}

/// The address of a file as the media controls take it: on Windows it is the path as it is.
fn address(file: &str) -> Option<String> {
    if file.is_empty() {
        None
    } else if cfg!(windows) {
        Some(format!("file://{file}"))
    } else {
        Some(url::Url::from_file_path(Path::new(file)).ok()?.into())
    }
}

/// A length a player gave in seconds.
fn seconds(length: f32) -> Option<Duration> {
    Duration::try_from_secs_f32(length).ok()
}

/// The window's handle, which Windows knows the controls by.
#[cfg(windows)]
fn handle_of(window: Option<&Window>) -> Option<*mut std::ffi::c_void> {
    use raw_window_handle::{HasWindowHandle as _, RawWindowHandle};
    match window?.window_handle().ok()?.as_raw() {
        RawWindowHandle::Win32(handle) => Some(handle.hwnd.get() as *mut std::ffi::c_void),
        _ => None,
    }
}

/// Elsewhere they are known by name.
#[cfg(not(windows))]
const fn handle_of(_window: Option<&Window>) -> Option<*mut std::ffi::c_void> {
    None
}

/// How far a key that names no distance moves in a track, in seconds.
const SKIP: f32 = 10.0;

/// What a media key asks of the session's player, or nothing where that cannot do it.
fn command(event: &MediaControlEvent, player: &MediaPlayerInfo) -> Option<UiCommand> {
    let ask = |action: &str, value: Option<Value>| {
        Some(UiCommand::MediaControl {
            action: action.to_owned(),
            value,
        })
    };
    let seek = |to: f32| {
        let to = to.clamp(0.0, player.length_secs.max(0.0));
        ask("seek", Some(json!(to))).filter(|_| player.can_seek)
    };
    let along = |way: &SeekDirection, by: f32| match way {
        SeekDirection::Forward => seek(player.position_secs + by),
        SeekDirection::Backward => seek(player.position_secs - by),
    };
    match event {
        MediaControlEvent::Play => ask("play", None),
        MediaControlEvent::Pause => ask("pause", None),
        MediaControlEvent::Toggle if player.state == "playing" => ask("pause", None),
        MediaControlEvent::Toggle => ask("play", None),
        MediaControlEvent::Stop => ask("stop", None),
        MediaControlEvent::Next if player.can_next => ask("next", None),
        MediaControlEvent::Previous if player.can_previous => ask("previous", None),
        MediaControlEvent::Seek(way) => along(way, SKIP),
        MediaControlEvent::SeekBy(way, by) => along(way, by.as_secs_f32()),
        MediaControlEvent::SetPosition(MediaPosition(at)) => seek(at.as_secs_f32()),
        MediaControlEvent::SetVolume(volume) if player.volume.is_some() => {
            ask("volume", Some(json!(volume.clamp(0.0, 1.0))))
        }
        MediaControlEvent::SetShuffle(on) if player.shuffle.is_some() => {
            ask("shuffle", Some(json!(on)))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_media_key_asks_only_what_the_player_can_do() {
        let player = MediaPlayerInfo {
            state: "playing".to_owned(),
            can_next: true,
            can_seek: true,
            length_secs: 100.0,
            position_secs: 95.0,
            ..MediaPlayerInfo::default()
        };
        let asked = |event| match command(&event, &player) {
            Some(UiCommand::MediaControl { action, value }) => (action, value),
            _ => (String::new(), None),
        };
        assert_eq!(asked(MediaControlEvent::Toggle), ("pause".to_owned(), None));
        assert_eq!(asked(MediaControlEvent::Next).0, "next");
        assert_eq!(asked(MediaControlEvent::Previous).0, "", "there is none");
        let on = asked(MediaControlEvent::Seek(SeekDirection::Forward));
        assert_eq!(
            on,
            ("seek".to_owned(), Some(json!(100.0_f32))),
            "to its end"
        );
        assert_eq!(
            asked(MediaControlEvent::SetVolume(0.5)).0,
            "",
            "it has none"
        );
        assert_eq!(asked(MediaControlEvent::Quit).0, "", "that is not theirs");
    }
}
