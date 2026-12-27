/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! `selkies service forget`: removes what the server keeps of this user, which the installer has it do
//! for the user who removes Selkies. What the user made or received stays: an RTC configuration, a
//! file of tokens, and the documents printed to the page.
//!
//! It runs with the rights of the user it is for, in a folder that is that user's, so a link put
//! there leads it nowhere the user could not go.

use std::io::{self, ErrorKind};
use std::path::Path;

use selkies_winsec::files::state_dir_in;

use crate::files::winspool::PORT_FILE;

/// The files the server and its commands make in the state directory, but for the saved display
/// layout, which goes as it is put back: a server that still runs holds it, and needs it yet, and
/// one that Windows refuses is the only record of how the user had the displays.
const MADE: [&str; 8] = [
    "selkies.pem",
    "selkies.key",
    super::password::FILE,
    crate::pelorus::configs::FILE,
    crate::pelorus::credentials::FILE,
    "server.log",
    "server.old.log",
    "display-layout.lock",
];
/// The print spool, which goes where no document waits in it; the printer's own file there does too.
const SPOOL: &str = "print";
/// The display layout from before a server changed it.
const LAYOUT: &str = "display-layout.txt";

/// Remove what is kept of this user.
pub(super) fn forget() -> Result<String, String> {
    let dir =
        state_dir_in(|name| std::env::var_os(name)).ok_or("the environment has no profile")?;
    if !dir.is_dir() {
        return Ok("nothing is kept of this user".to_string());
    }
    // A layout a server left behind is put back while it is known.
    crate::display::win32_display::restore_left_layout(false);
    let kept =
        remove(&dir).map_err(|error| format!("{} could not be cleared: {error}", dir.display()))?;
    Ok(left(&dir, kept))
}

/// What is said of `dir` once it was cleared, where `kept` is whether something is in it.
fn left(dir: &Path, kept: bool) -> String {
    if dir.join(LAYOUT).exists() {
        format!(
            "what the server made is removed, but for the saved display layout in {}, which Windows \
             did not let be put back; run this again with the computer unlocked",
            dir.display()
        )
    } else if kept {
        format!(
            "what the server made is removed; {} keeps your own files",
            dir.display()
        )
    } else {
        format!("{} is removed", dir.display())
    }
}

/// Remove what the server made in `dir`, and `dir` where nothing else is in it; whether something
/// else is.
#[expect(
    clippy::disallowed_methods,
    reason = "files of fixed names in the state directory"
)]
fn remove(dir: &Path) -> io::Result<bool> {
    let gone = |done: io::Result<()>| match done {
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        done => done,
    };
    // One that cannot go, as the log of a server that still runs, does not keep the others.
    let mut failed = None;
    let made = MADE.iter().map(|name| dir.join(name));
    for path in made.chain([dir.join(SPOOL).join(PORT_FILE)]) {
        if let Err(error) = gone(std::fs::remove_file(path)) {
            failed = Some(error);
        }
    }
    let emptied = |dir: &Path| match gone(std::fs::remove_dir(dir)) {
        Err(error) if error.kind() == ErrorKind::DirectoryNotEmpty => Ok(false),
        done => done.map(|()| true),
    };
    emptied(&dir.join(SPOOL))?;
    match failed {
        Some(error) => Err(error),
        None => emptied(dir).map(|emptied| !emptied),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_the_server_made_goes_and_what_the_user_made_stays() {
        let top = tempfile::tempdir().unwrap();
        let dir = top.path().join("Selkies");
        let fill = |names: &[&str]| {
            std::fs::create_dir_all(dir.join(SPOOL)).unwrap();
            for name in names {
                std::fs::write(dir.join(name), "x").unwrap();
            }
        };
        fill(&MADE);
        std::fs::write(dir.join(SPOOL).join(PORT_FILE), "x").unwrap();
        assert!(!remove(&dir).unwrap());
        assert!(!dir.exists(), "nothing of the user's was there");
        assert!(!remove(&dir).unwrap(), "a second time finds nothing");

        fill(&MADE);
        fill(&["rtc.json", "print/letter.pdf"]);
        assert!(remove(&dir).unwrap());
        let mut left: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(left, ["print", "rtc.json"]);
        assert!(dir.join("print/letter.pdf").is_file());
    }

    /// A server started by hand runs on as the product is removed, and has yet to put the user's
    /// monitors back.
    #[test]
    fn a_layout_a_server_holds_stays_for_it() {
        use std::os::windows::fs::OpenOptionsExt;
        let top = tempfile::tempdir().unwrap();
        let file = |name: &str| top.path().join(name);
        std::fs::write(file(LAYOUT), "x").unwrap();
        std::fs::write(file("selkies.key"), "x").unwrap();
        let mut held = std::fs::OpenOptions::new();
        let held = held.write(true).create(true).truncate(false).share_mode(0);
        let _held = held.open(file("display-layout.lock")).unwrap();
        assert!(remove(top.path()).is_err());
        assert!(file(LAYOUT).exists() && !file("selkies.key").exists());
    }
}
