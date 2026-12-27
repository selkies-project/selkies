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
//! would close on the answer, so a console that is this program's own waits for a key. Whoever comes
//! from there has seen no address yet, so the answer says where the page of the service is.

use std::io::{self, BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};

use selkies_winsec::files::{create_private, state_dir};
use windows::Win32::System::Console::{
    CONSOLE_MODE, ENABLE_ECHO_INPUT, GetConsoleMode, GetStdHandle, STD_INPUT_HANDLE, SetConsoleMode,
};

use crate::http::{local_page, ports};
use crate::server::{hold_window, owns_console};
use crate::settings::{Settings, scan_args};

/// The name of the file in the state directory.
pub(super) const FILE: &str = "password.txt";

/// Ask for the password and keep it.
pub(super) fn set() -> Result<String, String> {
    let done = ask().and_then(|password| {
        let path = keep_own(&password)?;
        let service = super::installed_with();
        Ok(told(&path, service.as_deref(), &|name| {
            std::env::var(name).ok()
        }))
    });
    if owns_console() {
        match &done {
            Ok(text) => println!("\nDone: {text}."),
            Err(error) => println!("\nNothing was changed: {error}."),
        }
        hold_window();
    }
    done
}

/// What is said once the password is in `path`: where to sign in and as whom, by the arguments of the
/// service, if there is one, and the user's environment `env`.
fn told(path: &Path, service: Option<&[String]>, env: &dyn Fn(&str) -> Option<String>) -> String {
    let settings = Settings::parse(service.unwrap_or_default(), env);
    let user = settings.basic_auth_user();
    let kept = format!("the password is in {}", path.display());
    let Some(args) = service else {
        let program = std::env::current_exe().map_or_else(
            |_| "selkies.exe".to_string(),
            |program| program.display().to_string(),
        );
        return format!(
            "{kept}. Nothing starts the server by itself here: open {program}, which says where its page is, and \
             sign in as {user}. A server that runs already takes the new password when it is started again"
        );
    };
    if let Some(named) = other_file(path, args, env) {
        return format!(
            "{kept}, and the service reads another file, {named}: this one is for a server you start by hand"
        );
    }
    let (page, warns) = page(&settings);
    format!(
        "{kept}. The service starts the server within a minute; sign in as {user} to the page{page}.{warns} A server \
         that runs already goes on with the password before: sign out of Windows and in again, or have an \
         administrator run \"Restart-Service Selkies\" in PowerShell"
    )
}

/// The file the service with the arguments `args` reads the password from, where that is not `path`.
fn other_file(
    path: &Path,
    args: &[String],
    env: &dyn Fn(&str) -> Option<String>,
) -> Option<String> {
    let named = scan_args(args).0.remove("basic_auth_password_file")?;
    let own = env("USERPROFILE")
        .is_some_and(|home| same_file(&Path::new(&home).join(named.trim()), path));
    (!own).then(|| named.trim().to_string())
}

/// Where the page of a server with `settings` is, to be read after the word itself, and the sentence
/// behind it on what the browser says of its certificate. Nothing where it answers at addresses of its
/// own, and no sentence where the certificate is the user's.
fn page(settings: &Settings) -> (String, &'static str) {
    if settings.was_provided("addr") && !settings.public().on {
        return (String::new(), "");
    }
    let page = local_page(settings);
    let warns = if page.starts_with("https:") && settings.https_cert().is_empty() {
        " The browser warns of its certificate, which the server made itself."
    } else {
        ""
    };
    (format!(" at {page}"), warns)
}

/// Whether two paths are the same to Windows, which does not tell their letters' cases apart.
fn same_file(one: &Path, other: &Path) -> bool {
    one.as_os_str().to_string_lossy().to_lowercase()
        == other.as_os_str().to_string_lossy().to_lowercase()
}

/// Ask for the password of a server that was started from Explorer without one, and keep it; the file
/// it is in.
pub(super) fn first() -> Result<PathBuf, String> {
    println!("Nobody has set a password for this server yet, and it does not start without one.");
    ask().and_then(|password| keep_own(&password))
}

/// What is said in place of starting a server with the settings `own` from Explorer, where the service
/// with the arguments `args` runs and opens the same port. `set` is the file of a password that was
/// asked for just now, which the service has waited for unless it reads another. Otherwise it is the
/// service's page only where something `answers` at the port; where nothing does, the service has no
/// server there, and one is started by hand.
pub(super) fn left_to_the_service(
    args: &[String],
    set: Option<&Path>,
    own: &Settings,
    env: &dyn Fn(&str) -> Option<String>,
    answers: impl Fn(i64) -> bool,
) -> Option<String> {
    // The file is named from the user's profile, where this process is not.
    let nameless = [args, &["--basic-auth-password-file=".to_string()]].concat();
    let service = Settings::parse(&nameless, env);
    let wanted = ports(own);
    let shared: Vec<i64> = ports(&service)
        .into_iter()
        .filter(|port| wanted.contains(port))
        .collect();
    if shared.is_empty() {
        return None;
    }
    if let Some(set) = set
        && other_file(set, args, env).is_none()
    {
        return Some(told(set, Some(args), env));
    }
    shared.into_iter().any(answers).then(|| {
        let (page, warns) = page(&service);
        format!(
            "nothing was started: the service on this computer streams this desktop already. Sign in as {} to \
             its page{page}.{warns} If that is not Selkies, another program has taken the service's port",
            service.basic_auth_user()
        )
    })
}

/// Keep `password` for this user's servers; the file it is in.
fn keep_own(password: &str) -> Result<PathBuf, String> {
    let dir = state_dir().map_err(|error| format!("no folder for the password: {error}"))?;
    keep(password, &dir)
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
    twice(prompted)
}

/// How often a password that was mistyped is asked for.
const TRIES: usize = 3;

/// The password `prompted` answers twice the same, or why none was in [`TRIES`].
fn twice(mut prompted: impl FnMut(&str) -> Result<String, String>) -> Result<String, String> {
    let mut prompt =
        "What you type is not shown. A password for this user's Selkies server: ".to_string();
    let mut wrong = String::new();
    for _ in 0..TRIES {
        let typed = prompted(&prompt).and_then(|password| {
            if prompted("Again: ")? == password {
                Ok(password)
            } else {
                Err("the two were not the same".to_string())
            }
        });
        match typed {
            Ok(password) => return Ok(password),
            Err(error) => wrong = error,
        }
        prompt = format!("Not taken, {wrong}. The password once more: ");
    }
    Err(wrong)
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
    fn a_mistyped_password_is_asked_for_again() {
        let ask = |answers: &[&str]| {
            let mut answers = answers.iter();
            let mut asked = Vec::new();
            let password = twice(|prompt| {
                asked.push(prompt.to_string());
                match answers.next() {
                    Some(answer) if !answer.is_empty() => Ok((*answer).to_string()),
                    _ => Err("the password is empty".to_string()),
                }
            });
            (password, asked)
        };
        assert_eq!(ask(&["a", "a"]).0.unwrap(), "a");
        let (password, asked) = ask(&["a", "b", "", "c", "c"]);
        assert_eq!(password.unwrap(), "c");
        assert!(asked[2].contains("the two were not the same"), "{asked:?}");
        assert!(asked[3].contains("the password is empty"), "{asked:?}");
        let (password, asked) = ask(&[]);
        assert_eq!((password.is_err(), asked.len()), (true, TRIES));
    }

    #[test]
    fn the_answer_says_where_the_page_of_the_service_is() {
        let path = Path::new(r"C:\Users\t\AppData\Local\Selkies\password.txt");
        let env = |name: &str| match name {
            "USERPROFILE" => Some(r"C:\Users\t".to_string()),
            "USERNAME" => Some("Tester".to_string()),
            _ => None,
        };
        let of = |args: Option<&[&str]>| {
            let args: Option<Vec<String>> =
                args.map(|args| args.iter().map(ToString::to_string).collect());
            told(path, args.as_deref(), &env)
        };
        let file = r"--basic-auth-password-file=appdata\Local\Selkies\password.txt";
        let alone = of(Some(&[file]));
        assert!(
            alone.contains("as Tester to the page at http://localhost:8080. A server that runs"),
            "{alone}"
        );
        assert!(alone.contains("Restart-Service Selkies"), "{alone}");
        let reached = of(Some(&["--public", "--enable-https", "--port=9000", file]));
        assert!(
            reached.contains("at https://localhost:9000. The browser warns of its certificate"),
            "{reached}"
        );
        let other = of(Some(&[r"--basic-auth-password-file=D:\p.txt"]));
        assert!(other.contains(r"reads another file, D:\p.txt"), "{other}");
        let none = of(None);
        assert!(
            none.contains(".exe, which says where its page is") && none.contains("as Tester"),
            "{none}"
        );
    }

    #[test]
    fn a_double_click_beside_the_service_leads_to_its_page() {
        let path = Path::new(r"C:\Users\t\AppData\Local\Selkies\password.txt");
        let env = |name: &str| match name {
            "USERPROFILE" => Some(r"C:\Users\t".to_string()),
            "USERNAME" => Some("Tester".to_string()),
            _ => None,
        };
        let file = r"--basic-auth-password-file=AppData\Local\Selkies\password.txt";
        let said = |args: &[&str], set, own: &[&str], answers| {
            let texts =
                |args: &[&str]| -> Vec<String> { args.iter().map(ToString::to_string).collect() };
            let own = Settings::parse(&texts(own), &env);
            left_to_the_service(&texts(args), set, &own, &env, |_| answers)
        };
        let reached = ["--public", "--enable-https", file];
        let runs = said(&reached, None, &[], true).unwrap();
        assert!(
            runs.contains(
                "Sign in as Tester to its page at https://localhost:8080. The browser warns of its \
                 certificate, which the server made itself. If that is not"
            ),
            "{runs}"
        );
        assert_eq!(
            said(&reached, None, &[], false),
            None,
            "nobody serves there"
        );
        assert_eq!(said(&reached, None, &["--port=9000"], true), None);
        let waited = said(&reached, Some(path), &[], false).unwrap();
        assert!(
            waited.contains("starts the server within a minute"),
            "{waited}"
        );
        let other = [r"--basic-auth-password-file=D:\p.txt"];
        assert_eq!(said(&other, Some(path), &[], false), None);
        assert!(said(&other, Some(path), &[], true).is_some());
    }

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
