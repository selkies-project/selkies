/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! Files that go to a session from this device, and those an application in it asks for.
//!
//! The device's own dialog picks the files; what is picked goes up in slices, so that a large
//! file is never held whole. An application's open dialog gets the files picked here in its
//! private folder, and what one saves comes down where the user said. Whatever fails, the dialog
//! is cancelled, so that the application does not wait for an answer that never comes.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use selkies_client_core::http::SelkiesHttpClient;
use selkies_ui::state::FilePrompt;
use serde_json::{Value, json};

use crate::picked::PickedFile;
use crate::taken::blocking;

/// How many files of a folder go up, and how deep in it they are looked for.
const MOST_FILES: usize = 10_000;
const DEEPEST: usize = 32;

/// The route files go to that no dialog asked for.
const UPLOADS: &str = "/api/upload";

/// A file to send, with the path it is to have there.
type Sent = (PickedFile, String);

/// The files under what was picked, each by its path from the folder that holds the pick, and why
/// some are left out, where any are.
fn listed(picked: &[PickedFile]) -> (Vec<Sent>, Option<String>) {
    let opened = picked.iter().filter(|file| file.path().is_none());
    let mut out: Vec<Sent> = opened.map(|file| (file.clone(), file.name())).collect();
    let mut left_out = None;
    let mut open = Vec::new();
    let mut take = |open: &mut Vec<_>, path: PathBuf, folder: &str, depth: usize| {
        let Some(name) = path.file_name() else {
            return;
        };
        if let Some(name) = name.to_str() {
            open.push((path.clone(), format!("{folder}{name}"), depth));
        } else {
            let why = format!("{} has a name that cannot be sent", path.display());
            left_out.get_or_insert(why);
        }
    };
    for path in picked.iter().filter_map(PickedFile::path) {
        take(&mut open, path.to_owned(), "", 0);
    }
    let mut end = None;
    while let Some((path, name, depth)) = open.pop() {
        if out.len() >= MOST_FILES {
            end = Some(format!("only the first {MOST_FILES} files are sent"));
            break;
        }
        // A link is left alone: it may lead anywhere, in a circle as well.
        let Ok(kind) = path.symlink_metadata().map(|m| m.file_type()) else {
            continue;
        };
        if kind.is_file() || (depth == 0 && path.is_file()) {
            out.push((path.into(), name));
        } else if kind.is_dir() && depth < DEEPEST {
            let inside = std::fs::read_dir(&path).into_iter().flatten().flatten();
            for entry in inside {
                take(&mut open, entry.path(), &format!("{name}/"), depth + 1);
            }
        } else if kind.is_dir() {
            end = Some(format!("{name} is too deep in its folder"));
        }
    }
    (out, end.or(left_out))
}

/// Sends one file through an upload route.
async fn send_one(
    http: &SelkiesHttpClient,
    route: &str,
    to: &str,
    file: &PickedFile,
    way: &Way,
) -> Result<(), String> {
    let name = match file.path() {
        Some(path) => path.display().to_string(),
        None => file.name(),
    };
    let file = file.clone();
    http.upload_open(route, to, &name, move || file.open(), &way.sent)
        .await
        .map_err(|e| e.to_string())
}

/// The names of what was picked, without those that cannot be sent.
pub fn names(picked: &[PickedFile]) -> Vec<String> {
    let known = picked.iter().filter(|file| {
        let path = file.path();
        path.is_none_or(|path| path.file_name().and_then(|name| name.to_str()).is_some())
    });
    known.map(PickedFile::name).collect()
}

/// How much of what was picked the session has, and how much there is.
#[derive(Debug, Default)]
pub struct Way {
    pub sent: AtomicU64,
    pub size: AtomicU64,
}

impl Way {
    /// Takes in how large the files are together, off the threads the session runs on.
    async fn measure(&self, files: &[Sent]) {
        let files: Vec<PickedFile> = files.iter().map(|(file, _)| file.clone()).collect();
        let sizes = blocking(move || {
            let size = |file: &PickedFile| match file.path() {
                Some(path) => path.metadata(),
                None => file.open()?.metadata(),
            };
            Ok(files
                .iter()
                .filter_map(|file| Some(size(file).ok()?.len()))
                .sum())
        });
        self.size.store(sizes.await.unwrap_or(0), Ordering::Relaxed);
    }
}

/// Sends files and folders into a folder of the session, and returns their names. Where some cannot
/// go the others do, and it is an error all the same: whoever sent them would count on all.
pub async fn send(
    http: &SelkiesHttpClient,
    folder: &str,
    picked: &[PickedFile],
    way: &Way,
) -> Result<String, String> {
    let (files, left_out) = listed(picked);
    way.measure(&files).await;
    let folder = folder.trim_matches('/');
    for (file, name) in &files {
        let to = if folder.is_empty() {
            name.clone()
        } else {
            format!("{folder}/{name}")
        };
        send_one(http, UPLOADS, &to, file, way).await?;
    }
    if let Some(why) = left_out {
        return Err(why);
    }
    Ok(names(picked).join(", "))
}

fn route(id: &str, leaf: &str) -> String {
    format!("/api/file-dialog/{id}/{leaf}")
}

/// Whether a dialog's name is one a route can be made of.
fn is_dialog(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The dialog a server's message opens, or `None` where it is none.
pub fn asked(message: &Value) -> Option<FilePrompt> {
    let word = |key: &str| message.get(key).and_then(Value::as_str).unwrap_or_default();
    let on = |key: &str| message.get(key) == Some(&Value::Bool(true));
    let known =
        word("event") == "ask" && matches!(word("mode"), "open" | "save") && is_dialog(word("id"));
    known.then(|| FilePrompt {
        id: word("id").to_owned(),
        save: word("mode") == "save",
        directory: on("directory"),
        multiple: on("multiple"),
        name: crate::keep::local_name(word("name")),
    })
}

/// Hands an application the files picked for its open dialog; with none, cancels it.
pub async fn answer_open(
    http: &SelkiesHttpClient,
    id: &str,
    picked: &[PickedFile],
    way: &Way,
) -> Result<(), String> {
    let sent = async {
        let (files, left_out) = listed(picked);
        way.measure(&files).await;
        if let Some(why) = left_out {
            log::warn!(target: "front", "the application is handed less than was picked: {why}");
        }
        for (file, name) in &files {
            send_one(http, &route(id, "upload"), name, file, way).await?;
        }
        let tops = names(picked);
        if files.is_empty() {
            return answer(http, id, "cancel").await;
        }
        http.post_json(
            &route(id, "answer"),
            &json!({"action": "open", "paths": tops}),
        )
        .await
        .map_err(|e| e.to_string())
    };
    if let Err(err) = sent.await {
        let _ = answer(http, id, "cancel").await;
        return Err(err);
    }
    Ok(())
}

/// Answers a dialog with a word: `save`, `cancel`, or `decline`.
pub async fn answer(http: &SelkiesHttpClient, id: &str, word: &str) -> Result<(), String> {
    http.post_json(&route(id, "answer"), &json!({"action": word}))
        .await
        .map_err(|e| e.to_string())
}

/// Writes the file an application saved to where the user said.
pub async fn take_saved(
    http: &SelkiesHttpClient,
    id: &str,
    to: &PickedFile,
) -> Result<PathBuf, String> {
    if !is_dialog(id) {
        return Err("no such dialog".to_owned());
    }
    let bytes = http
        .fetch(&route(id, "file"))
        .await
        .map_err(|e| e.to_string())?;
    let to = to.clone();
    let written = tokio::task::spawn_blocking(move || to.write(&bytes));
    let written = written.await.map_err(|e| e.to_string())?;
    written.map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_folder_goes_up_with_the_paths_under_it_and_without_its_links() {
        let root = std::env::temp_dir().join(format!("selkies-sent-{}", std::process::id()));
        std::fs::create_dir_all(root.join("trip/day one")).expect("made");
        std::fs::write(root.join("trip/day one/a.jpg"), b"a").expect("written");
        std::fs::write(root.join("note.txt"), b"n").expect("written");
        #[cfg(unix)]
        std::os::unix::fs::symlink("/", root.join("trip/all")).expect("linked");
        let picked: [PickedFile; 2] = [root.join("trip").into(), root.join("note.txt").into()];
        let names = || {
            let (files, left_out) = listed(&picked);
            let mut names: Vec<String> = files.into_iter().map(|(_, name)| name).collect();
            names.sort();
            (names, left_out)
        };
        let all = ["note.txt", "trip/day one/a.jpg"].map(str::to_owned);
        assert_eq!(names(), (all.to_vec(), None));
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::ffi::OsStrExt as _;
            let odd = std::ffi::OsStr::from_bytes(b"men\xfc.txt");
            std::fs::write(root.join("trip").join(odd), b"n").expect("written");
            let (names, left_out) = names();
            assert_eq!(names, all, "the others go");
            assert!(left_out.expect("it is said").contains("trip/men"));
        }
        std::fs::remove_dir_all(&root).expect("removed");
    }

    #[test]
    fn a_dialog_whose_name_is_no_name_is_not_shown() {
        let ask = |id: &str| json!({"event": "ask", "mode": "save", "id": id, "name": "../x.pdf"});
        let shown = asked(&ask("0123456789abcdef0123456789abcdef")).expect("a dialog");
        assert_eq!((shown.save, shown.name.as_str()), (true, "x.pdf"));
        assert_eq!(asked(&ask("../../../api/recording/0000000000")), None);
    }
}
