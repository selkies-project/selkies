/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! `selkies service password`: asks for the password of this user's server and keeps it in the file
//! the service of the installer names, [`FILE`] in the profile.
//!
//! The password is typed twice without being shown, or read as one line where the input is no
//! console. It is never an argument, which other programs can read, and the file is made with a list
//! that lets this user, SYSTEM, and the Administrators in alone, which the server asks for before it
//! believes one. The installer offers this as its last step and in the Start menu, where the window
//! would close on the answer, so a console that is this program's own waits for a key.

use std::io::{self, BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};

use windows::Win32::System::Console::{
    CONSOLE_MODE, ENABLE_ECHO_INPUT, GetConsoleMode, GetConsoleProcessList, GetStdHandle,
    STD_INPUT_HANDLE, SetConsoleMode,
};

use selkies_winsec::files::{create_private, state_dir};

use crate::settings::Settings;

/// The name of the file in the state directory.
pub(super) const FILE: &str = "password.txt";

/// Ask for the password and keep it.
pub(super) fn set() -> Result<String, String> {
    let done = ask().and_then(|password| {
        let dir = state_dir().map_err(|error| format!("no folder for the password: {error}"))?;
        let path = keep(&password, &dir)?;
        let user = Settings::parse(&[], &|name| std::env::var(name).ok());
        Ok(format!(
            "the password is in {}; sign in to the page as {}. A service that waited for it starts the server within \
             a minute, and a server that runs takes a new one when it is started again",
            path.display(),
            user.basic_auth_user()
        ))
    });
    // SAFETY: the list is as long as said.
    if unsafe { GetConsoleProcessList(&mut [0; 2]) } == 1 {
        match &done {
            Ok(text) => println!("\nDone: {text}."),
            Err(error) => println!("\nNothing was changed: {error}."),
        }
        println!("Press Enter to close this window.");
        let _ = io::stdin().lock().read_line(&mut String::new());
    }
    done
}

/// Write `password` to its file in `dir`, in the place of an earlier one.
fn keep(password: &str, dir: &Path) -> Result<PathBuf, String> {
    let path = dir.join(FILE);
    create_private(&path)
        .and_then(|mut file| file.write_all(password.as_bytes()))
        .map_err(|error| format!("the password was not saved in {}: {error}", path.display()))?;
    Ok(path)
}

/// The password whoever is at the console types, twice the same, or the line of an input that is
/// none.
fn ask() -> Result<String, String> {
    if !io::stdin().is_terminal() {
        return line();
    }
    let _hidden = Hidden::new();
    let prompted = |prompt: &str| {
        print!("{prompt}");
        let _ = io::stdout().flush();
        let typed = line();
        println!();
        typed
    };
    let password = prompted("A password for this user's Selkies server: ")?;
    if prompted("Again: ")? == password {
        Ok(password)
    } else {
        Err("the two were not the same".to_string())
    }
}

/// One line of the input, which is not empty.
fn line() -> Result<String, String> {
    let mut line = String::new();
    io::stdin()
        .lock()
        .read_line(&mut line)
        .map_err(|error| format!("the password could not be read: {error}"))?;
    let password = line.trim_end_matches(['\r', '\n']);
    if password.is_empty() {
        Err("the password is empty".to_string())
    } else {
        Ok(password.to_string())
    }
}

/// The console, showing nothing of what is typed until this is dropped.
struct Hidden(Option<CONSOLE_MODE>);

impl Hidden {
    fn new() -> Self {
        let mut mode = CONSOLE_MODE::default();
        // SAFETY: the handle is this process's input, and the mode outlives the calls.
        let hidden = unsafe {
            GetStdHandle(STD_INPUT_HANDLE).and_then(|input| {
                GetConsoleMode(input, &mut mode)?;
                SetConsoleMode(input, mode & !ENABLE_ECHO_INPUT)
            })
        };
        Self(hidden.is_ok().then_some(mode))
    }
}

impl Drop for Hidden {
    fn drop(&mut self) {
        if let Some(mode) = self.0 {
            // SAFETY: as in `new`.
            let _ = unsafe {
                GetStdHandle(STD_INPUT_HANDLE).and_then(|input| SetConsoleMode(input, mode))
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_server_believes_the_file_and_takes_the_password_as_typed() {
        let dir = tempfile::tempdir().unwrap();
        for password in ["first", " a word, \"quoted\" \u{d55c} "] {
            let path = keep(password, dir.path()).unwrap();
            assert_eq!(path, dir.path().join(FILE));
            let args = [format!("--basic-auth-password-file={}", path.display())];
            let settings = Settings::parse(&args, &|_| None);
            assert_eq!(settings.basic_auth_password(), password);
        }
    }

    #[test]
    fn a_folder_that_is_not_there_is_an_error_that_names_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let error = keep("word", &dir.path().join("none")).unwrap_err();
        assert!(error.contains(FILE) && !error.contains(": word"), "{error}");
    }
}
