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

use std::path::{Path, PathBuf};

use selkies_client_core::http::SelkiesHttpClient;
use selkies_ui::state::FilePrompt;
use serde_json::{Value, json};

/// How many files of a folder go up, and how deep in it they are looked for.
const MOST_FILES: usize = 10_000;
const DEEPEST: usize = 32;

/// The route files go to that no dialog asked for.
const UPLOADS: &str = "/api/upload";

/// A file to send, with the path it is to have there.
type Sent = (PathBuf, String);

/// The files under what was picked, each by its path from the folder that holds the pick.
fn listed(picked: &[PathBuf]) -> Vec<Sent> {
    let mut out = Vec::new();
    let mut open: Vec<(PathBuf, String, usize)> = picked
        .iter()
        .filter_map(|path| Some((path.clone(), path.file_name()?.to_str()?.to_owned(), 0)))
        .collect();
    while let Some((path, name, depth)) = open.pop() {
        if out.len() >= MOST_FILES {
            break;
        }
        // A link is left alone: it may lead anywhere, in a circle as well.
        let Ok(kind) = path.symlink_metadata().map(|m| m.file_type()) else {
            continue;
        };
        if kind.is_file() || (depth == 0 && path.is_file()) {
            out.push((path, name));
        } else if kind.is_dir() && depth < DEEPEST {
            let inside = std::fs::read_dir(&path).into_iter().flatten().flatten();
            open.extend(inside.filter_map(|entry| {
                let own = entry.file_name().into_string().ok()?;
                Some((entry.path(), format!("{name}/{own}"), depth + 1))
            }));
        }
    }
    out
}

/// Sends files and folders into a folder of the session, and returns their names.
pub async fn send(
    http: &SelkiesHttpClient,
    folder: &str,
    picked: &[PathBuf],
) -> Result<String, String> {
    let files = listed(picked);
    let folder = folder.trim_matches('/');
    for (path, name) in &files {
        let to = if folder.is_empty() {
            name.clone()
        } else {
            format!("{folder}/{name}")
        };
        http.upload_from(UPLOADS, &to, path)
            .await
            .map_err(|e| e.to_string())?;
    }
    let names: Vec<&str> = picked
        .iter()
        .filter_map(|path| path.file_name()?.to_str())
        .collect();
    Ok(names.join(", "))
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
    picked: &[PathBuf],
) -> Result<(), String> {
    let sent = async {
        let files = listed(picked);
        for (path, name) in &files {
            http.upload_from(&route(id, "upload"), name, path).await?;
        }
        let tops: Vec<&str> = picked
            .iter()
            .filter_map(|path| path.file_name()?.to_str())
            .collect();
        if files.is_empty() {
            return http
                .post_json(&route(id, "answer"), &json!({"action": "cancel"}))
                .await;
        }
        http.post_json(
            &route(id, "answer"),
            &json!({"action": "open", "paths": tops}),
        )
        .await
    };
    if let Err(err) = sent.await {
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
pub async fn take_saved(http: &SelkiesHttpClient, id: &str, to: &Path) -> Result<PathBuf, String> {
    if !is_dialog(id) {
        return Err("no such dialog".to_owned());
    }
    let bytes = http
        .fetch(&route(id, "file"))
        .await
        .map_err(|e| e.to_string())?;
    let to = to.to_owned();
    let written = tokio::task::spawn_blocking(move || {
        std::fs::write(&to, bytes)?;
        crate::keep::mark_as_foreign(&to);
        Ok(to)
    });
    let written: std::io::Result<PathBuf> = written.await.map_err(|e| e.to_string())?;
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
        let mut names: Vec<String> = listed(&[root.join("trip"), root.join("note.txt")])
            .into_iter()
            .map(|(_, name)| name)
            .collect();
        names.sort();
        assert_eq!(names, ["note.txt", "trip/day one/a.jpg"]);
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
