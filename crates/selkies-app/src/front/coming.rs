/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What the user downloads from the file manager, and how far it is.
//!
//! One that takes longer than a moment is told of in a notice that stays until it is there. Several
//! share it, so that they do not cover the picture.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use selkies_client_core::http::{SelkiesHttpClient, Source};
#[cfg(any(target_os = "android", target_os = "ios"))]
use selkies_ui::contract::UiCommand;
use selkies_ui::state::{FileEntry, ToastLevel};
use tokio::time::{Instant, MissedTickBehavior, interval_at};

use super::tells::Tells;
use super::{FrontController, SessionUpdate, prints};
use crate::taken;

/// How often it is told how far a download is, and how long one may take without a word.
const TOLD: Duration = Duration::from_secs(1);

/// What the button that opens a file that came is known by, before the file's path.
#[cfg(any(target_os = "android", target_os = "ios"))]
pub(super) const OPEN: &str = "kept:";

/// A download on its way.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Coming {
    /// The bytes that came.
    pub came: u64,
    /// The bytes there are, where the file manager said.
    pub size: Option<u64>,
}

/// The downloads on their way, each by its name.
pub(super) type Downloads = BTreeMap<String, Coming>;

/// Downloads what `source` names, and tells `tx` how far it is and what came of it.
pub(super) async fn download(
    http: SelkiesHttpClient,
    source: Source<'_>,
    size: Option<u64>,
    tx: Tells<SessionUpdate>,
) {
    let name = taken::name_of(source);
    let came = AtomicU64::new(0);
    let mut work = pin!(taken::download(&http, source, &came));
    let mut turns = interval_at(Instant::now() + TOLD, TOLD);
    turns.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let result = loop {
        tokio::select! {
            result = &mut work => break result,
            _ = turns.tick() => {
                let came = came.load(Ordering::Relaxed);
                let (name, coming) = (name.clone(), Coming { came, size });
                // One that finds no room is made good by the next.
                let _ = tx.try_send(SessionUpdate::FileComing { name, coming });
            }
        }
    };
    let _ = tx
        .send(SessionUpdate::FileDownloaded { name, result })
        .await;
}

/// The size of the file at `path`, where it is among those `listed`.
pub(super) fn size_of(listed: &[FileEntry], path: &str) -> Option<u64> {
    listed.iter().find(|file| file.path == path)?.size
}

/// How much of all came: in percent where every size is known, else in bytes.
fn amount(downloads: &Downloads) -> String {
    let came = downloads.values().map(|coming| coming.came);
    let came = came.fold(0, u64::saturating_add);
    let mut sizes = downloads.values().map(|coming| coming.size);
    let size = sizes.try_fold(0, |all: u64, size| Some(all.saturating_add(size?)));
    match size {
        // A file may have grown since it was listed.
        Some(size) if size > 0 => {
            let percent = u128::from(came) * 100 / u128::from(size);
            format!("{}%", percent.min(99))
        }
        _ => taken::size_label(came),
    }
}

impl FrontController {
    /// Shows how far a download is.
    pub(super) fn hear_coming(&mut self, name: String, coming: Coming) {
        self.downloads.insert(name, coming);
        self.show_downloads();
    }

    /// Says what came of a download.
    pub(super) fn hear_downloaded(&mut self, name: &str, result: Result<PathBuf, String>) {
        self.downloads.remove(name);
        self.show_downloads();
        match result {
            Ok(path) => self.tell_kept(&path),
            Err(why) => {
                let vars = [("file", name), ("why", why.as_str())];
                let words = self
                    .ui
                    .state
                    .translator()
                    .t_fmt("client.fileNotKept", &vars);
                self.ui.state.push_toast(ToastLevel::Error, words, 8_000);
            }
        }
    }

    /// Forgets the downloads of a session that is over.
    pub(super) fn end_downloads(&mut self) {
        self.downloads.clear();
        self.show_downloads();
    }

    /// Says where a file was put.
    pub(super) fn tell_kept(&mut self, path: &Path) {
        let vars = [("file", prints::placed(path))];
        let vars = vars.each_ref().map(|(name, text)| (*name, text.as_str()));
        let words = self.ui.state.translator().t_fmt("client.fileKept", &vars);
        #[cfg(any(target_os = "android", target_os = "ios"))]
        if crate::kept_phone::is_kept(path) {
            // A phone's user has no folder open beside the program.
            let open = UiCommand::PageTool(format!("{OPEN}{}", path.display()));
            self.ui.state.push_offer(words, "client.launch", open);
            return;
        }
        self.ui.state.push_toast(ToastLevel::Success, words, 5_000);
    }

    /// Opens a file that the notice of it offered to.
    #[cfg(any(target_os = "android", target_os = "ios"))]
    pub(super) fn open_kept(path: PathBuf) {
        if crate::kept_phone::is_kept(&path) {
            std::thread::spawn(move || {
                if let Err(err) = crate::kept_phone::open(&path) {
                    log::warn!(target: "files", "{} was not opened: {err}", path.display());
                }
            });
        }
    }

    fn show_downloads(&mut self) {
        let words = (!self.downloads.is_empty()).then(|| {
            let names = taken::some_names(self.downloads.keys().map(String::as_str));
            let amount = amount(&self.downloads);
            let vars = [("file", names.as_str()), ("amount", amount.as_str())];
            self.ui.state.translator().t_fmt("client.fileComing", &vars)
        });
        self.ui.state.say_downloads(words);
    }
}

#[cfg(test)]
mod tests {
    use selkies_ui::contract::ClientCapabilities;
    use selkies_ui::input::ViewportPreset;

    use super::super::tests::TempDirGuard;
    use super::*;
    use crate::vault::ClientVault;

    fn notices(front: &FrontController) -> Vec<&str> {
        let toasts = front.ui.state.toasts.iter();
        toasts.map(|toast| toast.message.as_str()).collect()
    }

    #[test]
    fn a_long_download_says_how_far_it_is_and_then_where_it_is_or_why_not() {
        let dir = TempDirGuard::new("coming");
        let vault = ClientVault::open(&dir.0).expect("a vault");
        let (metrics, able) = (
            ViewportPreset::Desktop720p.metrics(),
            ClientCapabilities::desktop_native(),
        );
        let mut front = FrontController::new(vault, metrics, able).expect("a front");
        let comes = |front: &mut FrontController, name: &str, came, size| {
            let (name, coming) = (name.to_owned(), Coming { came, size });
            front.apply_session_update(SessionUpdate::FileComing { name, coming });
        };
        let ends = |front: &mut FrontController, name: &str, result| {
            let name = name.to_owned();
            front.apply_session_update(SessionUpdate::FileDownloaded { name, result });
        };
        comes(&mut front, "a.iso", 10, Some(100));
        comes(&mut front, "a.iso", 35, Some(100));
        assert_eq!(notices(&front), ["Downloading a.iso: 35%"]);
        comes(&mut front, "b.iso", 65, Some(100));
        assert_eq!(notices(&front), ["Downloading a.iso, b.iso: 50%"]);
        // How large an archive will be nobody knows.
        comes(&mut front, "trip.zip", 2_000_000, None);
        assert_eq!(
            notices(&front),
            ["Downloading a.iso, b.iso, trip.zip: 2.0 MB"]
        );
        ends(&mut front, "trip.zip", Err("no answer".to_owned()));
        ends(&mut front, "a.iso", Ok(PathBuf::from("/home/ann/a.iso")));
        assert_eq!(
            notices(&front),
            [
                "Downloading b.iso: 65%",
                "trip.zip was not saved: no answer",
                "Saved: a.iso (/home/ann)"
            ]
        );
        front.end_downloads();
        assert_eq!(notices(&front).len(), 2, "the session took its own along");
    }

    #[test]
    fn a_download_that_grew_is_not_said_to_be_there_before_it_is() {
        let of = |came, size| {
            let coming = Coming { came, size };
            amount(&Downloads::from([(String::new(), coming)]))
        };
        assert_eq!(of(120, Some(100)), "99%");
        assert_eq!(of(0, Some(0)), "0 B");
        assert_eq!(of(u64::MAX, Some(u64::MAX)), "99%");
    }
}
