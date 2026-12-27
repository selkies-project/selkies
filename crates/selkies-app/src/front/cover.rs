/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The picture of the track the session's player plays, for the interface and for the system's media
//! controls.
//!
//! The server reads a track's picture once it is asked to, and names what came of it by an id. That is
//! fetched only where it is to be seen: while the player is on the screen, or its keys are the user's.
//! The system is given a file with the pixels, which this program writes itself. The address the
//! picture came from is not for another program, as what signs in there would have to go along.

use std::path::{Path, PathBuf};

use selkies_client_core::ClientCoreError;
use serde_json::Value;
use tokio::task::AbortHandle;

use super::{FrontController, SessionUpdate};
use crate::picture::{self, Picture};

/// The longest side of a picture that is shown. Servers send half of that.
const LONGEST: usize = 1024;
/// The folder of the file, among this program's own.
const FOLDER: &str = "cover";

/// A picture as it was fetched, and its file for the system.
#[derive(Clone, Debug)]
pub(super) struct Fetched {
    picture: Picture,
    file: Option<PathBuf>,
}

/// What is known of the track's picture.
#[derive(Default)]
pub(super) struct Cover {
    /// The player whose track it is.
    player: String,
    /// What the server named it, while the track has one.
    id: Option<String>,
    /// Whether the server has yet to read it, and was not asked to.
    unread: bool,
    /// The one that was asked for last, whether or not it came, and what asks.
    asked: Option<(String, Option<AbortHandle>)>,
    /// The file of the one that is shown.
    file: Option<PathBuf>,
}

/// Whether a server may name a picture so, as it goes into an address and a file's name.
fn is_id(name: &str) -> bool {
    let digit = |byte: u8| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte);
    name.len() == 32 && name.bytes().all(digit)
}

impl Cover {
    /// Takes what a `media_player` message says of the picture.
    fn hear(&mut self, message: &Value) {
        let player = message.get("player").and_then(Value::as_str);
        let player = player.unwrap_or_default();
        self.unread = false;
        match message.get("artwork") {
            // The one before stays until this one is read, unless it is of another player.
            Some(Value::Null) => {
                self.unread = true;
                if self.player != player {
                    self.id = None;
                }
            }
            Some(Value::String(name)) if is_id(name) => self.id = Some(name.clone()),
            _ => self.id = None,
        }
        player.clone_into(&mut self.player);
    }

    /// Gives up what is asked for.
    fn stop(&mut self) {
        if let Some((_, Some(task))) = self.asked.take() {
            task.abort();
        }
    }
}

/// Reads what a server sent as a picture, and writes it anew for the system into `folder`, in place of
/// the one before.
fn taken(bytes: &[u8], id: &str, folder: &Path) -> Result<Fetched, String> {
    let picture = picture::read(bytes)?;
    let (width, height) = picture.size();
    if width.max(height) > LONGEST {
        return Err(format!("{width}x{height} is too large"));
    }
    let written = picture.png().and_then(|png| {
        let _ = std::fs::remove_dir_all(folder);
        let file = folder.join(format!("{id}.png"));
        std::fs::create_dir_all(folder)
            .and_then(|()| std::fs::write(&file, png))
            .map_err(|error| error.to_string())?;
        Ok(file)
    });
    let file = written
        .inspect_err(|error| log::warn!(target: "media", "no file for the picture: {error}"))
        .ok();
    Ok(Fetched { picture, file })
}

impl FrontController {
    /// Takes what a `media_player` message says of the picture.
    pub(super) fn hear_cover(&mut self, message: &Value) {
        self.cover.hear(message);
        self.tend_cover();
        // The player as it was told of just now knows of no file.
        self.note_file();
    }

    /// Whether the picture is to be seen anywhere.
    fn shows_cover(&self) -> bool {
        let state = &self.ui.state;
        self.session.is_some()
            && state.on("media_artwork")
            && (self.ui.media_panel_open() || state.on("media_keys"))
    }

    /// Has the picture read, fetched, shown, or taken away, as the player and the user would have it.
    pub(super) fn tend_cover(&mut self) {
        if !self.shows_cover() {
            // What it is stays known, and it is fetched again where it is to be seen again.
            self.cover.stop();
            self.drop_cover();
            return;
        }
        if std::mem::take(&mut self.cover.unread) {
            self.send_control("media,artwork".to_owned());
        }
        let Some(id) = self.cover.id.clone() else {
            self.cover.stop();
            self.drop_cover();
            return;
        };
        if self.cover.asked.as_ref().is_some_and(|(of, _)| *of == id) {
            return;
        }
        self.cover.stop();
        let folder = self.vault.data_dir().join(FOLDER);
        let of = id.clone();
        let task = self.with_http(|http| async move {
            let fetched = http.fetch_media_artwork(&of).await;
            let name = of.clone();
            let read = tokio::task::spawn_blocking(move || {
                let bytes = fetched.map_err(|error: ClientCoreError| error.to_string())?;
                taken(&bytes, &name, &folder)
            });
            let read = read.await.unwrap_or_else(|error| Err(error.to_string()));
            let read = read.inspect_err(|error| {
                log::info!(target: "media", "the track's picture is not shown: {error}");
            });
            Some(SessionUpdate::Cover(of, read.ok()))
        });
        self.cover.asked = Some((id, task));
    }

    /// Shows a picture that came, if it is still of what plays.
    pub(super) fn take_cover(&mut self, id: &str, fetched: Option<Fetched>) -> bool {
        if self.cover.id.as_deref() != Some(id) {
            return false;
        }
        let Some(Fetched { picture, file }) = fetched else {
            self.drop_cover();
            return true;
        };
        let (width, height) = picture.size();
        let side = |side| u32::try_from(side).unwrap_or(0);
        let pixels = picture.pixels().to_vec();
        self.ui.state.set_cover(side(width), side(height), pixels);
        self.ui.rebuild();
        self.ui.mark_dirty();
        self.cover.file = file;
        self.note_file();
        true
    }

    /// Has the player carry the file with its picture, for the system.
    fn note_file(&mut self) {
        if let Some(player) = &mut self.ui.state.media_player {
            let file = self.cover.file.as_deref().and_then(Path::to_str);
            file.unwrap_or_default().clone_into(&mut player.artwork);
        }
    }

    fn drop_cover(&mut self) {
        self.cover.file = None;
        self.note_file();
        if self.ui.state.cover.take().is_some() {
            self.ui.rebuild();
            self.ui.mark_dirty();
        }
    }

    /// Forgets the picture of a session that is over, with its file.
    pub(super) fn end_cover(&mut self) {
        self.cover.stop();
        // It is kept while its player has a track without one.
        let _ = std::fs::remove_dir_all(self.vault.data_dir().join(FOLDER));
        self.drop_cover();
        self.cover = Cover::default();
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const FIRST: &str = "0123456789abcdef0123456789abcdef";
    const NEXT: &str = "ffffffffffffffffffffffffffffffff";

    #[test]
    fn a_picture_stays_until_the_next_one_of_the_player_is_read() {
        let mut cover = Cover::default();
        let mut hear = |player: &str, artwork: Value| {
            cover.hear(&json!({"player": player, "artwork": artwork}));
            (cover.id.clone(), cover.unread)
        };
        let named = |id: &str| Some(id.to_owned());
        assert_eq!(hear("one", Value::Null), (None, true));
        assert_eq!(hear("one", json!(FIRST)), (named(FIRST), false));
        assert_eq!(hear("one", Value::Null), (named(FIRST), true));
        assert_eq!(hear("one", json!(NEXT)), (named(NEXT), false));
        assert_eq!(hear("two", Value::Null), (None, true), "another's picture");
        assert_eq!(hear("two", json!("")), (None, false), "the track has none");
        for name in ["../../../../etc/passwd", "0123", &FIRST.to_uppercase()] {
            assert_eq!(hear("two", json!(name)), (None, false), "{name}");
        }
    }

    #[test]
    fn what_a_server_sends_is_written_anew_in_place_of_the_last() {
        let name = format!("selkies-app-cover-{}", std::process::id());
        let folder = std::env::temp_dir().join(name);
        let picture = |side: usize| Picture::new(side, 2, vec![9; side * 8]).expect("a picture");
        let mut sent = picture(2).png().expect("a file");
        sent.extend_from_slice(b"and something else");

        let first = taken(&sent, FIRST, &folder).expect("read");
        let file = first.file.expect("a file");
        assert_eq!(
            std::fs::read(&file).expect("there"),
            picture(2).png().expect("a file")
        );
        let next = taken(&sent, NEXT, &folder)
            .expect("read")
            .file
            .expect("a file");
        assert!(next.exists() && !file.exists());

        let large = picture(LONGEST + 1).png().expect("a file");
        assert!(taken(&large, FIRST, &folder).is_err());
        assert!(taken(b"<svg/>", FIRST, &folder).is_err());
        let _ = std::fs::remove_dir_all(&folder);
    }
}
