/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Tells of a newer release, once the user wants that: it is asked for at most once a day, in the
//! hub, and a notice there offers to open its page. Nothing is fetched or installed.

use std::time::{SystemTime, UNIX_EPOCH};

use selkies_client_core::http::newest::{RELEASES, Version, newest_release};
use selkies_ui::contract::UiCommand;
use selkies_ui::state::PageTool;
use serde_json::Value;
use tokio::sync::mpsc;

use super::{FrontController, FrontMode, WindowAction, tells};

/// The switch, a tool of the program's own: a setting is a server's to decide as well.
pub(super) const SWITCH: &str = "newer_version";
/// The button of the notice.
pub(super) const OPEN: &str = "newer_open";

/// The least seconds between two requests.
const DAY: u64 = 24 * 60 * 60;

#[derive(Debug)]
pub(super) struct Newer {
    /// This build's version, where it has one.
    own: Option<Version>,
    releases: String,
    /// The answer that is waited for.
    comes: Option<mpsc::Receiver<Option<Version>>>,
    /// The release the notice was for, which one start of the program tells of once.
    told: Option<Version>,
}

impl Default for Newer {
    fn default() -> Self {
        Self {
            own: Version::own(),
            releases: RELEASES.to_owned(),
            comes: None,
            told: None,
        }
    }
}

/// Whether a day has passed. A clock that was set back does not hold the next request up.
const fn is_due(last: u64, now: u64) -> bool {
    last.abs_diff(now) >= DAY
}

impl FrontController {
    /// Asks and tells where that is wanted and due.
    pub fn tend_newer(&mut self) {
        let now = SystemTime::now().duration_since(UNIX_EPOCH);
        self.tend_newer_at(now.map_or(0, |since| since.as_secs()));
    }

    fn tend_newer_at(&mut self, now: u64) {
        let Some(own) = self.newer.own else { return };
        if self.mode != FrontMode::Hub || !self.vault.prefs.tells_newer {
            return;
        }
        if let Some(comes) = &mut self.newer.comes {
            let Ok(found) = comes.try_recv() else {
                if comes.is_closed() {
                    self.newer.comes = None;
                }
                return;
            };
            self.newer.comes = None;
            self.keep_newest(now, found);
        }
        let last = self.vault.prefs.newest.clone();
        if last.as_ref().is_none_or(|(at, _)| is_due(*at, now)) {
            // Kept before it is asked, so that a program that is started again and again asks once.
            self.keep_newest(now, None);
            self.ask_newest();
        }
        let found = last.and_then(|(_, found)| Version::read(&found?));
        let Some(found) = found.filter(|found| own.is_older_than(*found)) else {
            return;
        };
        if self.newer.told.replace(found) != Some(found) {
            let words = self.ui.state.translator().t("client.newerThere");
            let words = words.replace("{version}", &found.to_string());
            let command = UiCommand::SetSetting {
                key: OPEN.to_owned(),
                value: Value::Bool(true),
            };
            self.ui.state.push_offer(words, "client.newerOpen", command);
            self.ui.mark_dirty();
        }
    }

    /// Keeps when the newest release was asked for, and which it was, or the one known before.
    fn keep_newest(&mut self, now: u64, found: Option<Version>) {
        let before = self.vault.prefs.newest.take().and_then(|(_, found)| found);
        let found = found.map(|found| found.to_string()).or(before);
        self.vault.prefs.newest = Some((now, found));
        let _ = self.vault.save_prefs();
    }

    fn ask_newest(&mut self) {
        let (tells, comes) = tells::channel(1, &self.painter);
        self.newer.comes = Some(comes);
        let releases = self.newer.releases.clone();
        self.runtime.spawn(async move {
            let found = newest_release(&releases).await;
            if let Err(error) = &found {
                log::info!(target: "front", "the newest release is not known: {error}");
            }
            let _ = tells.send(found.ok()).await;
        });
    }

    /// The switch for the hub, where this build has a version to compare.
    pub(super) fn newer_tools(&self) -> Vec<PageTool> {
        let here = self.newer.own.is_some() && self.mode == FrontMode::Hub;
        let tool = here.then(|| PageTool {
            card: "newer".to_owned(),
            id: SWITCH.to_owned(),
            name: self.ui.state.translator().t("client.newerLabel").to_owned(),
            on: Some(self.vault.prefs.tells_newer),
            own: false,
        });
        tool.into_iter().collect()
    }

    /// Turns the switch by the user's hand. What was found goes as it is turned off.
    pub(super) fn turn_newer(&mut self) {
        if self.newer.own.is_none() {
            return;
        }
        let prefs = &mut self.vault.prefs;
        prefs.tells_newer = !prefs.tells_newer;
        if !prefs.tells_newer {
            (self.newer.comes, self.newer.told) = (None, None);
            if let Some((_, found)) = &mut prefs.newest {
                *found = None;
            }
        }
        if let Err(error) = self.vault.save_prefs() {
            log::warn!(target: "front", "the choice is not kept: {error}");
        }
    }

    /// Opens the page of the release the notice was for.
    pub(super) fn open_newer(&mut self) {
        if let Some(found) = self.newer.told {
            let page = WindowAction::OpenPage(found.page());
            self.pending_actions.push(page);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read as _, Write as _};
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    use selkies_ui::contract::ClientCapabilities;
    use selkies_ui::input::ViewportPreset;
    use serde_json::json;

    use super::super::SessionUpdate;
    use super::super::tests::TempDirGuard;
    use super::*;
    use crate::vault::ClientVault;

    const NOW: u64 = 2_000_000_000;

    /// A front of version 2.4.0 whose releases a server of its own has, and how often that was asked.
    fn front(dir: &TempDirGuard, newest: &'static str) -> (FrontController, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a port");
        let at = listener.local_addr().expect("its address");
        let asked = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&asked);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.expect("a request");
                let _ = stream.read(&mut [0; 4096]);
                count.fetch_add(1, Ordering::SeqCst);
                let _ = write!(
                    stream,
                    "HTTP/1.1 302 Found\r\nlocation: https://x/releases/tag/{newest}\r\n\
                     content-length: 0\r\nconnection: close\r\n\r\n"
                );
            }
        });
        let vault = ClientVault::open(&dir.0).expect("open vault");
        let metrics = ViewportPreset::Desktop720p.metrics();
        let can = ClientCapabilities::desktop_native();
        let mut front = FrontController::new(vault, metrics, can).expect("create front controller");
        front.newer.own = Version::read("2.4.0");
        front.newer.releases = format!("http://{at}/releases");
        (front, asked)
    }

    /// Presses the switch, and gives what it shows then.
    fn press(front: &mut FrontController) -> Option<bool> {
        front.execute_ui_command(UiCommand::PageTool(SWITCH.to_owned()));
        front.newer_tools().first().and_then(|tool| tool.on)
    }

    /// Lets it do what it has to, until an answer that is waited for is there.
    fn tend(front: &mut FrontController, now: u64) {
        let until = Instant::now() + Duration::from_secs(10);
        front.tend_newer_at(now);
        while front.newer.comes.is_some() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
            front.tend_newer_at(now);
        }
    }

    fn offers(front: &FrontController) -> usize {
        let toasts = front.ui.state.toasts.iter();
        toasts.filter(|toast| toast.offer.is_some()).count()
    }

    #[test]
    fn nobody_is_asked_before_the_user_wants_it() {
        let dir = TempDirGuard::new("newer-off");
        let (mut front, asked) = front(&dir, "2.5.0");
        tend(&mut front, NOW);
        assert_eq!(asked.load(Ordering::SeqCst), 0);
        assert_eq!(front.vault.prefs.newest, None);
        front.apply_session_update(SessionUpdate::ServerSettings(
            json!({SWITCH: {"value": true, "locked": true}})
                .as_object()
                .expect("settings")
                .clone()
                .into(),
        ));
        tend(&mut front, NOW);
        assert_eq!(asked.load(Ordering::SeqCst), 0, "a server wants it");
        front.newer.own = None;
        assert_eq!(press(&mut front), None, "there is no switch");
        tend(&mut front, NOW);
        assert_eq!(asked.load(Ordering::SeqCst), 0, "a build without a version");
    }

    #[test]
    fn a_newer_release_is_asked_for_once_a_day_and_told_once() {
        let dir = TempDirGuard::new("newer-on");
        let (mut first, asked) = front(&dir, "2.5.0");
        assert_eq!(press(&mut first), Some(true));
        tend(&mut first, NOW);
        tend(&mut first, NOW + DAY - 1);
        assert_eq!((asked.load(Ordering::SeqCst), offers(&first)), (1, 1));
        let toast = first.ui.state.toasts.last().expect("a notice");
        assert!(toast.message.contains("2.5.0"), "{}", toast.message);
        let (_, command) = toast.offer.clone().expect("a button");
        first.execute_ui_command(command);
        let page = "https://github.com/selkies-project/selkies/releases/tag/2.5.0";
        assert!(
            first
                .pending_actions
                .iter()
                .any(|action| matches!(action, WindowAction::OpenPage(to) if to == page))
        );
        tend(&mut first, NOW + DAY);
        assert_eq!((asked.load(Ordering::SeqCst), offers(&first)), (2, 1));

        // Started anew on the same day, it tells what it knows and asks nobody.
        let releases = first.newer.releases.clone();
        drop(first);
        let (mut again, _) = front(&dir, "2.6.0");
        again.newer.releases = releases;
        tend(&mut again, NOW + DAY + 1);
        assert_eq!((asked.load(Ordering::SeqCst), offers(&again)), (2, 1));

        assert_eq!(press(&mut again), Some(false), "it was kept");
        assert_eq!(press(&mut again), Some(true));
        tend(&mut again, NOW + DAY + 2);
        assert_eq!(asked.load(Ordering::SeqCst), 2, "the day counts on");
    }

    #[test]
    fn the_version_there_is_is_not_told() {
        let dir = TempDirGuard::new("newer-same");
        let (mut front, asked) = front(&dir, "2.4.0");
        press(&mut front);
        tend(&mut front, NOW);
        assert_eq!((asked.load(Ordering::SeqCst), offers(&front)), (1, 0));
    }

    #[test]
    fn a_session_is_not_disturbed() {
        let dir = TempDirGuard::new("newer-session");
        let (mut front, asked) = front(&dir, "2.5.0");
        press(&mut front);
        front.mode = FrontMode::Streaming;
        assert!(front.newer_tools().is_empty());
        tend(&mut front, NOW);
        assert_eq!(asked.load(Ordering::SeqCst), 0);
    }
}
