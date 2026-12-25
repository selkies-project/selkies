/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Files on the Windows clipboard, both ways between the desktop and the pages.
//!
//! What a page uploads is put on the clipboard as it lands, so that it is pasted where it is wanted
//! without a look for the upload folder: the files that land one behind the other together, a
//! dropped folder as the folder ([`Uploads`]).
//!
//! Files copied in the desktop are announced to the controller pages of the primary display as
//! `clipboard_files`, `{"files": [{"path", "size_bytes"} or {"path", "directory": true}]}`, and a
//! page takes one through the download routes as any other of the file manager's. So the
//! announcement gives no page anything it could not have: it names only what lies under
//! `file_manager_path`, by the same confinement, and is left out where downloads are off. A copied
//! path is compared with the root's as text before anything looks it up, since a name another
//! program put on the clipboard may be another machine's, which would be sent this user's
//! credentials.
//!
//! Each way follows `enable_clipboard` in its direction. A session that shows another machine
//! leaves this one's clipboard alone.

use std::time::{Duration, Instant};

use serde_json::{Value as Json, json};

use super::FileRoot;

/// The uploads that end no further apart than this are offered together.
const BATCH: Duration = Duration::from_secs(5);
/// The most entries of one copy that are announced.
const MOST_ANNOUNCED: usize = 100;

/// The uploads offered together.
#[derive(Default)]
struct Uploads {
    /// Their names under the root, in the order they ended.
    names: Vec<String>,
    last: Option<Instant>,
}

impl Uploads {
    /// Take in the upload `name` that ended at `now`, in place of the earlier ones where they
    /// ended long before or the clipboard is no longer `ours`.
    fn add(&mut self, name: String, now: Instant, ours: bool) {
        let continued = self
            .last
            .is_some_and(|last| now.saturating_duration_since(last) <= BATCH);
        if !(ours && continued) {
            self.names.clear();
        }
        self.last = Some(now);
        if !self.names.contains(&name) {
            self.names.push(name);
        }
    }

    /// What is offered: every file or folder directly in the deepest folder that holds all of
    /// them.
    fn entries(&self) -> Vec<String> {
        let names: Vec<Vec<&str>> = self.names.iter().map(|n| n.split('/').collect()).collect();
        let Some(first) = names.first() else {
            return Vec::new();
        };
        let shared = names.iter().fold(first.len() - 1, |shared, name| {
            let alike = name.iter().zip(first).take_while(|(a, b)| a == b).count();
            shared.min(alike).min(name.len() - 1)
        });
        let mut entries: Vec<String> = Vec::new();
        for name in &names {
            let entry = name[..=shared].join("/");
            if !entries.contains(&entry) {
                entries.push(entry);
            }
        }
        entries
    }
}

/// A Windows path without the prefix that keeps it from being read further (`\\?\`), which few
/// programs take.
fn plain(path: &str) -> String {
    match path.strip_prefix(r"\\?\UNC\") {
        Some(share) => format!(r"\\{share}"),
        None => path.strip_prefix(r"\\?\").unwrap_or(path).to_string(),
    }
}

/// The part of `path` under the folder `base`, by their text alone and whatever the case;
/// `None` for the folder itself and for what is not under it.
fn under(base: &str, path: &str) -> Option<String> {
    let parts = |path: &str| -> Vec<String> {
        plain(path)
            .split(['\\', '/'])
            .filter(|part| !part.is_empty())
            .map(str::to_string)
            .collect()
    };
    let (base, path) = (parts(base), parts(path));
    let inside = path.len() > base.len()
        && base
            .iter()
            .zip(&path)
            .all(|(a, b)| a.to_lowercase() == b.to_lowercase());
    inside.then(|| path[base.len()..].join("/"))
}

/// What the pages are told of the copied `paths`: the ones under `root`, which `spellings` name,
/// confined and looked at as a download of them would be. Blocking.
fn announced(root: &FileRoot, spellings: &[String], paths: &[String]) -> Vec<Json> {
    paths
        .iter()
        .filter_map(|path| {
            let rel = spellings.iter().find_map(|base| under(base, path))?;
            let pinned = root.pin(&root.resolve_file_path(&rel)?).ok()?;
            Some(if pinned.is_file() {
                json!({"path": rel, "size_bytes": pinned.size()})
            } else {
                json!({"path": rel, "directory": true})
            })
        })
        .take(MOST_ANNOUNCED)
        .collect()
}

#[cfg(windows)]
pub use exchange::watch;

#[cfg(windows)]
mod exchange {
    use std::sync::{Arc, Weak};

    use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

    use super::super::{FilesState, UploadedFn};
    use super::*;
    use crate::clipboard::{Policy, X11Monitor};

    /// How long the clipboard is waited on at a time; a change ends the wait.
    const LOOK: Duration = Duration::from_secs(60);

    /// Exchange files with the desktop's clipboard for `state`'s root until it goes. What comes back
    /// is told of each upload that ends.
    pub fn watch(state: &Arc<FilesState>) -> UploadedFn {
        let (uploaded, uploads) = unbounded_channel::<String>();
        tokio::spawn(follow(Arc::downgrade(state), uploads));
        Arc::new(move |name| {
            let _ = uploaded.send(name.to_string());
        })
    }

    async fn follow(state: Weak<FilesState>, mut uploads: UnboundedReceiver<String>) {
        let monitor = tokio::task::spawn_blocking(|| X11Monitor::new(None)).await;
        let monitor = match monitor.unwrap_or_else(|e| Err(e.to_string())) {
            Ok(monitor) => Arc::new(monitor),
            Err(e) => {
                log::warn!(target: "server", "No files go over the clipboard: {e}");
                return;
            }
        };
        let mut offered = Uploads::default();
        loop {
            tokio::select! {
                changed = monitor.changed().wait(LOOK) => {
                    let Some(state) = state.upgrade() else { return };
                    if changed && monitor.changed().take() {
                        announce(&state, &monitor).await;
                    }
                }
                name = uploads.recv() => {
                    let (Some(name), Some(state)) = (name, state.upgrade()) else { return };
                    if Policy::from_settings().inbound() {
                        offered.add(name, Instant::now(), monitor.owns_selection());
                        offer(&state, &monitor, &offered).await;
                    }
                }
            }
        }
    }

    /// Put the uploads on the clipboard.
    async fn offer(state: &FilesState, monitor: &Arc<X11Monitor>, uploads: &Uploads) {
        let base = plain(&state.root.base().to_string_lossy());
        let base = base.trim_end_matches('\\');
        let paths: Vec<String> = uploads
            .entries()
            .iter()
            .map(|entry| format!(r"{base}\{}", entry.replace('/', r"\")))
            .collect();
        let monitor = monitor.clone();
        let put = tokio::task::spawn_blocking(move || monitor.offer_files(&paths)).await;
        if let Err(e) = put.unwrap_or_else(|e| Err(e.to_string())) {
            log::warn!(target: "server", "An upload was not put on the clipboard: {e}");
        }
    }

    /// The ways the root is spelled: as it resolves, and as it is configured.
    fn spellings(state: &FilesState) -> Vec<String> {
        let configured = crate::core::expand_user(&state.config.file_manager_path);
        [state.root.base(), configured.as_path()]
            .map(|base| base.to_string_lossy().into_owned())
            .into_iter()
            .filter(|base| !base.is_empty())
            .collect()
    }

    /// Tell the pages of the files another program copied.
    async fn announce(state: &Arc<FilesState>, monitor: &Arc<X11Monitor>) {
        if !(state.config.downloads && Policy::from_settings().outbound()) {
            return;
        }
        let Some(sessions) = state.hooks().sessions else {
            return;
        };
        let (from, monitor) = (state.clone(), monitor.clone());
        let files = tokio::task::spawn_blocking(move || {
            monitor
                .files()
                .map(|paths| announced(&from.root, &spellings(&from), &paths))
        })
        .await;
        match files.unwrap_or_else(|e| Err(e.to_string())) {
            Ok(files) if files.is_empty() => {}
            Ok(files) => {
                sessions.announce("clipboard_files", json!({"files": files}));
            }
            Err(e) => log::debug!(target: "server", "The copied files could not be read: {e}"),
        }
    }

    #[cfg(test)]
    mod tests {
        use parking_lot::Mutex;

        use super::*;
        use crate::files::{SessionDirectory, UplinkSession, testing};

        /// Keeps what the pages are told.
        #[derive(Default)]
        struct Pages(Mutex<Vec<(String, Json)>>);

        impl SessionDirectory for Pages {
            fn uplink_sessions(&self) -> Vec<UplinkSession> {
                Vec::new()
            }

            fn announce(&self, kind: &str, payload: Json) -> usize {
                self.0.lock().push((kind.to_string(), payload));
                1
            }

            fn controller_pages(&self) -> usize {
                1
            }
        }

        /// What `seen` gives once it gives something, waited for ten seconds.
        async fn soon<T>(mut seen: impl FnMut() -> Option<T>) -> T {
            for _ in 0..200 {
                if let Some(found) = seen() {
                    return found;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            panic!("nothing within ten seconds");
        }

        #[tokio::test(flavor = "multi_thread")]
        #[ignore = "takes the clipboard of the desktop it runs on"]
        async fn an_upload_is_pasted_and_a_copy_is_announced() {
            let defaults = crate::settings::Settings::parse(&[], &|_| None);
            crate::settings::install(defaults);
            let root = testing::scratch("copied");
            std::fs::write(root.join("a.txt"), "four").unwrap();
            let state = testing::state(&root, Arc::default());
            let pages = Arc::new(Pages::default());
            state.set_hooks(crate::files::Hooks {
                sessions: Some(pages.clone()),
                ..Default::default()
            });
            let uploaded = watch(&state);
            let explorer = X11Monitor::new(None).expect("a monitor");
            uploaded("a.txt");
            let own = format!(r"{}\a.txt", plain(&root.to_string_lossy()));
            let pasted = soon(|| explorer.files().ok().filter(|f| !f.is_empty())).await;
            assert_eq!(pasted, std::slice::from_ref(&own));
            explorer
                .offer_files(&[r"C:\Windows\win.ini".into(), own])
                .expect("the clipboard");
            let told = soon(|| pages.0.lock().pop()).await;
            assert_eq!(
                told,
                (
                    "clipboard_files".to_string(),
                    json!({"files": [{"path": "a.txt", "size_bytes": 4}]})
                )
            );
            assert!(pages.0.lock().is_empty(), "an upload is not announced");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn uploads(names: &[&str]) -> Uploads {
        let mut uploads = Uploads::default();
        let now = Instant::now();
        for name in names {
            uploads.add(name.to_string(), now, true);
        }
        uploads
    }

    #[test]
    fn uploads_are_offered_as_what_was_dropped() {
        for (names, entries) in [
            (&["a.txt"][..], &["a.txt"][..]),
            (&["a.txt", "b.txt", "a.txt"], &["a.txt", "b.txt"]),
            (&["in/a.txt", "in/b.txt"], &["in/a.txt", "in/b.txt"]),
            (
                &["trip/a.jpg", "trip/more/b.jpg", "trip/more/c/d.jpg"],
                &["trip/a.jpg", "trip/more"],
            ),
            (&["trip/a/b.jpg", "note.txt"], &["trip", "note.txt"]),
        ] {
            assert_eq!(uploads(names).entries(), entries, "{names:?}");
        }
        assert!(Uploads::default().entries().is_empty());
    }

    #[test]
    fn an_upload_after_a_pause_or_a_copy_stands_alone() {
        let start = Instant::now();
        let mut uploads = Uploads::default();
        uploads.add("a".into(), start, false);
        uploads.add("b".into(), start + BATCH, true);
        assert_eq!(uploads.entries(), ["a", "b"]);
        uploads.add("c".into(), start + BATCH * 3, true);
        assert_eq!(uploads.entries(), ["c"], "it ended long after");
        uploads.add("d".into(), start + BATCH * 3, false);
        assert_eq!(uploads.entries(), ["d"], "someone copied meanwhile");
    }

    #[test]
    fn only_a_path_under_the_folder_is_one_of_its_files() {
        let base = r"\\?\C:\Users\Ann\Files";
        for (path, rel) in [
            (r"C:\Users\Ann\Files\a.txt", Some("a.txt")),
            (r"c:\users\ann\FILES\In\B.txt", Some("In/B.txt")),
            (r"\\?\C:\Users\Ann\Files\a.txt", Some("a.txt")),
            (r"C:\Users\Ann\Files", None),
            (r"C:\Users\Ann\Files2\a.txt", None),
            (r"C:\Users\Ann\a.txt", None),
            (r"\\other\share\a.txt", None),
            ("", None),
        ] {
            assert_eq!(under(base, path).as_deref(), rel, "{path}");
        }
        let share = r"\\?\UNC\nas\home";
        assert_eq!(plain(share), r"\\nas\home");
        assert_eq!(under(share, r"\\NAS\home\a").as_deref(), Some("a"));
    }

    #[test]
    fn what_leaves_the_folder_is_not_announced() {
        let dir = tempfile::tempdir().unwrap();
        let root = super::super::confine::realpath(dir.path()).join("root");
        std::fs::create_dir_all(root.join("folder")).unwrap();
        std::fs::write(root.join("a.txt"), "four").unwrap();
        std::fs::write(root.with_file_name("secret"), "s").unwrap();
        let base = root.to_string_lossy().into_owned();
        let of = |rel: &str| format!("{base}/{rel}");
        let told = announced(
            &FileRoot::new(root),
            std::slice::from_ref(&base),
            &[
                of("a.txt"),
                of("folder"),
                of("../secret"),
                of("gone.txt"),
                of("folder/../../secret"),
                base.clone(),
            ],
        );
        assert_eq!(
            told,
            [
                json!({"path": "a.txt", "size_bytes": 4}),
                json!({"path": "folder", "directory": true}),
            ]
        );
    }
}
