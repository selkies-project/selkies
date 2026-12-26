/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The `launch` tool: the session's installed applications, started as the window manager's
//! applications menu starts them.

use std::process::Stdio;

use selkies_draw::apps::{self, Apps, Entry};
use serde_json::Value as Json;

use super::tools::{Output, desktop, started};

/// The entries a name picks: one whose id or name is the text, else the best-ranked of those
/// that match it.
fn pick<'a>(entries: &'a [Entry], wanted: &str) -> Vec<&'a Entry> {
    let needle = wanted.trim().to_lowercase();
    let id = needle.trim_end_matches(".desktop");
    let exact: Vec<&Entry> = entries
        .iter()
        .filter(|e| {
            e.id.trim_end_matches(".desktop").to_lowercase() == id
                || e.name.to_lowercase() == needle
        })
        .collect();
    if !exact.is_empty() {
        return exact;
    }
    let matching: Vec<&Entry> = entries.iter().filter(|e| e.matches(&needle)).collect();
    let best = matching.iter().map(|e| e.rank(&needle)).min();
    matching
        .into_iter()
        .filter(|e| Some(e.rank(&needle)) == best)
        .collect()
}

/// The command line that starts an entry, as the window manager's applications menu builds it.
fn entry_command(entry: &Entry, terminal: Option<&Vec<String>>) -> String {
    let mut argv = apps::exec_argv(&entry.exec, entry.icon.as_deref(), &entry.name, &entry.path);
    if entry.terminal
        && let Some(terminal) = terminal
    {
        let mut wrapped = terminal.clone();
        wrapped.append(&mut argv);
        argv = wrapped;
    }
    let command = apps::shell_command(&argv);
    match &entry.working_dir {
        Some(dir) => format!(
            "cd {} && {command}",
            apps::shell_command(std::slice::from_ref(dir))
        ),
        None => command,
    }
}

/// Start the application `app` names and answer with the window it opened, or list what is installed.
pub async fn launch(args: &Json) -> Output {
    let wanted = args
        .get("app")
        .and_then(Json::as_str)
        .unwrap_or("")
        .to_string();
    let Some(env) = crate::wm::session_env() else {
        return Output::fail(
            "No window manager runs in this session, so applications cannot be started here.",
        );
    };
    let chosen = tokio::task::spawn_blocking(move || {
        let terminal = apps::find_terminal(None);
        let apps = Apps::load(terminal.is_some());
        let mut names: Vec<String> = apps.entries.iter().map(|e| e.name.clone()).collect();
        names.sort();
        names.dedup();
        if wanted.trim().is_empty() {
            return Err(format!("Installed applications:\n{}", names.join("\n")));
        }
        let picked = pick(&apps.entries, &wanted);
        match picked.as_slice() {
            [] => Err(format!(
                "No installed application matches \"{wanted}\". Installed applications:\n{}",
                names.join("\n")
            )),
            [entry] => Ok((entry.name.clone(), entry_command(entry, terminal.as_ref()))),
            several => {
                let mut matches: Vec<&str> = several.iter().map(|e| e.name.as_str()).collect();
                matches.dedup();
                if matches.len() == 1 {
                    Ok((
                        several[0].name.clone(),
                        entry_command(several[0], terminal.as_ref()),
                    ))
                } else {
                    Err(format!(
                        "\"{wanted}\" matches several applications; name one exactly:\n{}",
                        matches.join("\n")
                    ))
                }
            }
        }
    })
    .await;
    let (name, command) = match chosen {
        Ok(Ok(found)) => found,
        Ok(Err(listing)) => return Output::ok(listing),
        Err(_) => return Output::fail("The applications could not be read."),
    };
    let before = desktop()
        .await
        .map(|(windows, _)| windows)
        .unwrap_or_default();
    let mut child = tokio::process::Command::from(env.command("sh"));
    child
        .args(["-c", &command])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    match child.spawn() {
        Ok(mut child) => {
            tokio::spawn(async move {
                let _ = child.wait().await;
            });
        }
        Err(e) => return Output::fail(format!("{name} could not be started: {e}")),
    }
    started(&name, &before).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn entry(id: &str, name: &str) -> Entry {
        Entry {
            id: id.to_string(),
            name: name.to_string(),
            comment: None,
            generic_name: None,
            keywords: Vec::new(),
            exec: id.to_string(),
            icon: None,
            path: PathBuf::from("/tmp"),
            terminal: false,
            emulator: false,
            working_dir: None,
            category: String::new(),
            wm_class: None,
        }
    }

    #[test]
    fn an_application_is_picked_by_its_exact_name_before_a_partial_one() {
        let entries = [
            entry("org.gnome.Calculator.desktop", "Calculator"),
            entry("calc-pro", "Calculator Pro"),
        ];
        let picked = pick(&entries, "calculator");
        assert_eq!(picked.len(), 1);
        assert_eq!(picked[0].name, "Calculator");
        assert_eq!(pick(&entries, "org.gnome.Calculator")[0].name, "Calculator");
        assert_eq!(pick(&entries, "pro")[0].name, "Calculator Pro");
        assert!(pick(&entries, "editor").is_empty());
    }
}
