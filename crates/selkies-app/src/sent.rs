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

use std::collections::HashSet;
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

/// The name each of `picked` gets there, or `None` where it cannot be sent. Those picked from
/// several folders may share one, whatever the case: the later ones are numbered, or each would
/// take the place of the one before.
fn tops(picked: &[PickedFile]) -> Vec<Option<String>> {
    let mut taken = HashSet::new();
    let names = picked.iter().map(|file| {
        let known = file
            .path()
            .is_none_or(|path| path.file_name().and_then(|name| name.to_str()).is_some());
        let name = known.then(|| file.name())?;
        let (stem, end) = match name.rfind('.') {
            Some(at) if at > 0 => name.split_at(at),
            _ => (&name[..], ""),
        };
        let numbered = (1..).map(|n| format!("{stem} ({n}){end}"));
        let mut free = std::iter::once(name.clone()).chain(numbered);
        free.find(|name| taken.insert(name.to_lowercase()))
    });
    names.collect()
}

/// The files under what was picked, each by its path from the folder that holds the pick, and why
/// some are left out, where any are.
fn listed(picked: &[PickedFile]) -> (Vec<Sent>, Option<String>) {
    let named: Vec<_> = picked.iter().zip(tops(picked)).collect();
    let opened = named.iter().filter(|(file, _)| file.path().is_none());
    let mut out: Vec<Sent> = opened
        .filter_map(|(file, name)| Some(((*file).clone(), name.clone()?)))
        .collect();
    let mut left_out = None;
    let mut open = Vec::new();
    let mut take = |open: &mut Vec<_>, path: PathBuf, name: Option<String>, depth: usize| {
        if let Some(name) = name {
            open.push((path, name, depth));
        } else {
            let why = format!("{} has a name that cannot be sent", path.display());
            left_out.get_or_insert(why);
        }
    };
    for (file, name) in named {
        if let Some(path) = file.path() {
            take(&mut open, path.to_owned(), name, 0);
        }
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
                let inner = entry.file_name();
                let inner = inner.to_str().map(|inner| format!("{name}/{inner}"));
                take(&mut open, entry.path(), inner, depth + 1);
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

/// The names what was picked has there, without what cannot be sent.
pub fn names(picked: &[PickedFile]) -> Vec<String> {
    tops(picked).into_iter().flatten().collect()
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
        ..FilePrompt::default()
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

/// What tells the server that an application is to have the session's own files `at`, or is to save
/// under `name` in the folder that is.
fn from_session(at: &[String], name: Option<&str>) -> Value {
    match name {
        Some(name) => {
            let folder = at.first().map_or("", String::as_str);
            json!({"action": "save", "session": folder, "name": name})
        }
        None => json!({"action": "open", "session": at}),
    }
}

/// Answers a dialog from the session's own files; where the server does not take that, cancels it.
pub async fn answer_from_session(
    http: &SelkiesHttpClient,
    id: &str,
    at: &[String],
    name: Option<&str>,
) -> Result<(), String> {
    let answered = http
        .post_json(&route(id, "answer"), &from_session(at, name))
        .await;
    if let Err(err) = answered {
        let _ = answer(http, id, "cancel").await;
        return Err(err.to_string());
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
    fn files_of_one_name_from_several_folders_all_go_up() {
        let root = std::env::temp_dir().join(format!("selkies-alike-{}", std::process::id()));
        let mut picked: Vec<PickedFile> = Vec::new();
        for (folder, name) in [("a", "bill.pdf"), ("b", "bill.pdf"), ("c", "Bill.pdf")] {
            std::fs::create_dir_all(root.join(folder)).expect("made");
            let at = root.join(folder).join(name);
            std::fs::write(&at, folder).expect("written");
            picked.push(at.into());
        }
        // A phone gives a name without a folder.
        let open = std::fs::File::open(root.join("a/bill.pdf")).expect("opened");
        picked.push(PickedFile::Open {
            name: "bill.pdf".to_owned(),
            file: Some(open.into()),
        });
        let all = ["bill.pdf", "bill (1).pdf", "Bill (2).pdf", "bill (3).pdf"];
        assert_eq!(names(&picked), all, "what an application is told");
        let (files, left_out) = listed(&picked);
        assert_eq!(left_out, None);
        let mut sent: Vec<_> = files
            .iter()
            .map(|(file, name)| {
                let from = std::io::read_to_string(file.open().expect("open"));
                (name.as_str(), from.expect("read"))
            })
            .collect();
        sent.sort();
        let from = |name: &str, folder: &str| (name.to_owned(), folder.to_owned());
        let sent: Vec<_> = sent
            .iter()
            .map(|(name, folder)| from(name, folder))
            .collect();
        let whole = [
            from("Bill (2).pdf", "c"),
            from("bill (1).pdf", "b"),
            from("bill (3).pdf", "a"),
            from("bill.pdf", "a"),
        ];
        assert_eq!(sent, whole);
        std::fs::remove_dir_all(&root).expect("removed");
    }

    #[test]
    fn an_application_is_told_of_the_sessions_files_as_its_server_takes_them() {
        let at = ["docs/a.txt".to_owned()];
        let open = json!({"action": "open", "session": ["docs/a.txt"]});
        assert_eq!(from_session(&at, None), open);
        let save = json!({"action": "save", "session": "docs", "name": "b.txt"});
        assert_eq!(from_session(&["docs".to_owned()], Some("b.txt")), save);
    }

    #[test]
    fn a_dialog_whose_name_is_no_name_is_not_shown() {
        let ask = |id: &str| json!({"event": "ask", "mode": "save", "id": id, "name": "../x.pdf"});
        let shown = asked(&ask("0123456789abcdef0123456789abcdef")).expect("a dialog");
        assert_eq!((shown.save, shown.name.as_str()), (true, "x.pdf"));
        assert_eq!(asked(&ask("../../../api/recording/0000000000")), None);
    }
}
