/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The folder the client keeps its things in: where it is, who else is at it, and how all of it goes.
//!
//! On Windows the folder is in the local part of the profile, which does not follow the user to other
//! computers with the key that lies in it. One that an earlier build made in the roaming part goes on
//! being used. A folder [`BESIDE`] beside the program comes before both, so that a program on a stick
//! or in a folder of its own leaves nothing in the profile.
//!
//! What decides over the logins must not be anybody's to put there: a folder beside the program counts
//! only where it is this user's and no other account could fill it ([`selkies_winsec`]). A volume
//! that keeps no owners, as most sticks do, has nobody to ask about; who holds it has what is on it.
//! Nor does it count where it came from the internet, unpacked beside the program by the user.
//!
//! Each running client holds a lock in its folder ([`Held`]). What a client that was killed left is
//! removed by the next that starts with nobody else there, and all of it goes, or moves, only then.
//! What goes has a name the client gives: the folder may be one the user has other things in.

use std::fs::{self, File};
use std::io::{self, ErrorKind, Read as _};
use std::path::{Path, PathBuf};

/// The folder's name in the profile.
pub const NAME: &str = "selkies-client";
/// The folder beside the program that is used in place of one in the profile.
pub const BESIDE: &str = "selkies-client-data";
/// Locked for as long as a client runs, shared among them.
const RUNNING: &str = "running.lock";
/// The file that makes a folder one of a client's.
pub(crate) const KEY: &str = "vault.key";
/// The files the client makes in its folder.
const FILES: [&str; 8] = [
    KEY,
    "vault.enc",
    "vault.lock",
    "prefs.json",
    "tls_pins.json",
    "client.log",
    "client.log.old",
    RUNNING,
];
/// Its folders, for what is of use while it runs. The files copied in a session have locks of their own
/// ([`crate::copied`]), by which they are swept.
pub(crate) const COVER: &str = "cover";
const COPIED: &str = "copied";
/// Those of the files that say whom the client believes, and what it opens.
const TOLD: [&str; 4] = [KEY, "vault.enc", "prefs.json", "tls_pins.json"];
/// The documents printed in a session that found no place among the downloads, which are the user's.
const PRINTED: &str = "printed";

/// Where the client's things are.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Place {
    /// The folder, absent for a user without one.
    pub folder: Option<PathBuf>,
    /// The folder beside the program that everything can be moved into.
    pub offered: Option<PathBuf>,
    /// The folder beside the program that is there and not used, and why.
    pub refused: Option<(PathBuf, Refused)>,
}

/// Why a folder beside the program is not used.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refused {
    /// Others could have filled it, or it cannot be told; what the system says.
    Others(String),
    /// This file of it came from the internet.
    Internet(&'static str),
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Others(why) => f.write_str(why),
            Self::Internet(file) => write!(f, "its {file} came from the internet"),
        }
    }
}

/// Where the client's things are: in `named`, beside the program, or in the profile. No folder where
/// the user has none: one that all share is none, since whoever made it first would own what is kept
/// there.
#[must_use]
pub fn place(named: Option<&Path>) -> Place {
    if let Some(named) = named {
        return Place {
            folder: Some(named.to_owned()),
            ..Place::default()
        };
    }
    placed(beside_program(), in_profile(), is_ours)
}

fn placed(
    beside: Option<PathBuf>,
    profile: Option<PathBuf>,
    is_ours: impl Fn(&Path) -> io::Result<()>,
) -> Place {
    let mut place = Place {
        folder: profile,
        ..Place::default()
    };
    let Some(beside) = beside else {
        return place;
    };
    if beside.symlink_metadata().is_err() {
        place.offered = Some(beside);
        return place;
    }
    let refused = match from_internet(&beside) {
        Some(file) => Some(Refused::Internet(file)),
        None => is_ours(&beside)
            .err()
            .map(|e| Refused::Others(e.to_string())),
    };
    match refused {
        None => place.folder = Some(beside),
        Some(why) => place.refused = Some((beside, why)),
    }
    place
}

/// The first of the files the client believes that Windows marked as one from the internet or from a
/// site it warns of, as a browser does with a download and Explorer with what it unpacks of one.
fn from_internet(folder: &Path) -> Option<&'static str> {
    TOLD.into_iter().find(|name| {
        let mut mark = Vec::new();
        let stream = File::open(folder.join(format!("{name}:Zone.Identifier")));
        stream.is_ok_and(|stream| {
            let read = stream.take(MARK_BYTES).read_to_end(&mut mark);
            read.is_ok() && is_outside(&String::from_utf8_lossy(&mark))
        })
    })
}

/// How much of a mark is read.
const MARK_BYTES: u64 = 4096;

/// Whether a mark names zone 3, the internet, or 4, the sites that are warned of.
fn is_outside(mark: &str) -> bool {
    let zones = mark.lines().filter_map(|line| line.split_once('='));
    let mut zones = zones.filter(|(name, _)| name.trim().eq_ignore_ascii_case("ZoneId"));
    zones.any(|(_, zone)| matches!(zone.trim(), "3" | "4"))
}

/// The folder beside the program, whether it is there or not. The installed program has none, since
/// its folder goes with it.
fn beside_program() -> Option<PathBuf> {
    if !cfg!(windows) || cfg!(test) {
        return None;
    }
    let folder = std::env::current_exe().ok()?.parent()?.to_owned();
    let installed = dirs::data_local_dir()?.join("Programs/Selkies Client");
    let is_installed = fs::canonicalize(&folder).ok() == fs::canonicalize(installed).ok();
    (!is_installed).then(|| folder.join(BESIDE))
}

/// Whether the installer put this program where it is.
#[cfg(windows)]
pub(crate) fn is_installed() -> bool {
    beside_program().is_none()
}

fn in_profile() -> Option<PathBuf> {
    if cfg!(windows) {
        return newest(dirs::config_dir(), dirs::config_local_dir());
    }
    Some(dirs::config_dir()?.join(NAME))
}

/// The folder in the local part of the profile, or the one in the roaming part where that alone was
/// used so far.
fn newest(roaming: Option<PathBuf>, local: Option<PathBuf>) -> Option<PathBuf> {
    let [roaming, local] = [roaming, local].map(|part| part.map(|part| part.join(NAME)));
    let is_used = |folder: &PathBuf| folder.join(KEY).is_file();
    if local.as_ref().is_some_and(is_used) {
        return local;
    }
    roaming.filter(is_used).or(local)
}

#[cfg(windows)]
fn is_ours(folder: &Path) -> io::Result<()> {
    if !selkies_winsec::files::own_dir(folder, is_own)? {
        let folder = folder.display();
        log::warn!(target: "vault", "{folder} is not closed to other accounts: it holds your logins");
    }
    Ok(())
}

#[cfg(not(windows))]
fn is_ours(_: &Path) -> io::Result<()> {
    Ok(())
}

/// Makes the folder beside the program, closed to other accounts where the volume knows of them.
fn make(folder: &Path) -> io::Result<()> {
    fs::create_dir(folder)?;
    is_ours(folder).inspect_err(|_| {
        let _ = fs::remove_dir(folder);
    })
}

/// A client's hold on its folder, for as long as it runs.
#[derive(Debug)]
pub struct Held(#[expect(dead_code, reason = "it is held, not read")] File);

impl Held {
    /// Takes hold of `folder`, and removes what a killed client left where no other is at it. Nothing
    /// is held, and nothing removed, on a file system without locks.
    #[must_use]
    pub fn on(folder: &Path) -> Option<Self> {
        let lock = open_lock(folder).ok()?;
        if lock.try_lock().is_ok() {
            sweep(folder);
            lock.unlock().ok()?;
        }
        lock.lock_shared().ok()?;
        Some(Self(lock))
    }
}

/// Whether a server may name a picture so, as it goes into an address and a file's name.
pub(crate) fn is_cover(name: &str) -> bool {
    let digit = |byte: u8| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte);
    name.len() == 32 && name.bytes().all(digit)
}

/// Removes the pictures of tracks in `folder`, and the folder where nothing else is in it.
pub(crate) fn clear_covers(folder: &Path) {
    let named = |name: &String| name.strip_suffix(".png").is_some_and(is_cover);
    for name in names(folder).into_iter().filter(named) {
        let _ = fs::remove_file(folder.join(name));
    }
    let _ = fs::remove_dir(folder);
}

/// Opens the lock as it is, since Windows cuts no file short that another has locked, and to read it
/// too, without which not every system shares a lock.
fn open_lock(folder: &Path) -> io::Result<File> {
    let mut options = File::options();
    options.read(true).write(true).create(true).truncate(false);
    options.open(folder.join(RUNNING))
}

/// Removes what is of no use once the client that made it is gone.
fn sweep(folder: &Path) {
    clear_covers(&folder.join(COVER));
    let _ = fs::remove_dir(folder.join(COPIED));
    for name in names(folder) {
        if is_half_written(&name) {
            let _ = fs::remove_file(folder.join(name));
        }
    }
}

fn names(folder: &Path) -> Vec<String> {
    let entries = fs::read_dir(folder).into_iter().flatten().flatten();
    let names = entries.map(|entry| entry.file_name().into_string());
    names.filter_map(Result::ok).collect()
}

/// Whether a file is one of the client's that was not whole yet, `.prefs.json.tmp.<process>`.
fn is_half_written(name: &str) -> bool {
    let named = name.strip_prefix('.').and_then(|n| n.split_once(".tmp."));
    named.is_some_and(|(of, process)| FILES.contains(&of) && process.parse::<u32>().is_ok())
}

/// Whether a file of the folder is the client's own.
fn is_own(name: &str) -> bool {
    let is_damaged = |name: &str| {
        name.strip_suffix(".damaged")
            .is_some_and(|of| TOLD.contains(&of))
    };
    FILES.contains(&name) || is_damaged(name) || is_half_written(name)
}

/// Holds `folder` alone, for removing it.
///
/// # Errors
///
/// Where another client is at it.
fn alone(folder: &Path) -> io::Result<File> {
    let lock = open_lock(folder)?;
    if matches!(lock.try_lock(), Err(fs::TryLockError::WouldBlock)) {
        let why = "another Selkies Client is running; close it first";
        return Err(io::Error::new(ErrorKind::ResourceBusy, why));
    }
    Ok(lock)
}

/// Removes what the client made in `folder`, and the folder where nothing else is in it. Returns
/// whether it is gone; what stays is the user's.
///
/// # Errors
///
/// Where another client is at it, or a file cannot be removed; the others are removed all the same.
pub fn remove(folder: &Path) -> io::Result<bool> {
    if !folder.is_dir() {
        return Ok(true);
    }
    let lock = alone(folder)?;
    let mut failed = None;
    let mut note = |done: io::Result<()>| match done {
        Err(why) if why.kind() != ErrorKind::NotFound => failed = Some(why),
        _ => {}
    };
    clear_covers(&folder.join(COVER));
    crate::copied::remove_abandoned(&folder.join(COPIED));
    let _ = fs::remove_dir(folder.join(COPIED));
    let own = |name: &String| is_own(name) && name != RUNNING;
    for name in names(folder).into_iter().filter(own) {
        note(fs::remove_file(folder.join(name)));
    }
    drop(lock);
    note(fs::remove_file(folder.join(RUNNING)));
    if let Some(why) = failed {
        return Err(why);
    }
    let _ = fs::remove_dir(folder.join(PRINTED));
    match fs::remove_dir(folder) {
        Ok(()) => Ok(true),
        Err(why) if why.kind() == ErrorKind::DirectoryNotEmpty => Ok(false),
        Err(why) => Err(why),
    }
}

/// Moves what the client keeps in `from` into `to`, which it makes. Where that fails, all of it stays
/// where it is.
///
/// # Errors
///
/// Where another client is at it, `to` is there already or cannot be made, or a file cannot be read or
/// written.
pub fn move_into(from: &Path, to: &Path) -> io::Result<()> {
    let lock = alone(from)?;
    make(to)?;
    let kept = names(from)
        .into_iter()
        .filter(|name| is_own(name) && !is_half_written(name) && name != RUNNING);
    let copied = kept.into_iter().try_for_each(|name| {
        fs::copy(from.join(&name), to.join(&name))?;
        File::options().write(true).open(to.join(name))?.sync_all()
    });
    drop(lock);
    if let Err(why) = copied {
        let _ = remove(to);
        return Err(why);
    }
    if let Err(why) = remove(from) {
        log::warn!(target: "vault", "{} is not removed: {why}", from.display());
    }
    Ok(())
}

/// Removes everything the client keeps on this computer: its folder, the one a build of before made,
/// and what other programs were told of it. Returns what was done, for the user to read.
///
/// # Errors
///
/// What could not be removed, and why.
pub fn forget(named: Option<&Path>) -> Result<String, String> {
    let mut folders: Vec<PathBuf> = place(named).folder.into_iter().collect();
    if named.is_none() {
        let profile = if cfg!(windows) {
            [dirs::config_dir(), dirs::config_local_dir()]
        } else {
            [dirs::config_dir(), None]
        };
        folders.extend(profile.into_iter().flatten().map(|part| part.join(NAME)));
        folders.sort();
        folders.dedup();
    }
    let mut said = Vec::new();
    let mut failed = Vec::new();
    for folder in folders.iter().filter(|folder| folder.is_dir()) {
        match remove(folder) {
            Ok(true) => said.push(format!("{} is removed", folder.display())),
            Ok(false) => said.push(format!("{} keeps files of your own", folder.display())),
            Err(why) => failed.push(format!("{} is not removed: {why}", folder.display())),
        }
    }
    if named.is_none() {
        match crate::handlers::forget_handlers() {
            Ok(true) => said.push("links and files open with it no more".to_owned()),
            Ok(false) => {}
            Err(why) => failed.push(why.to_string()),
        }
    }
    if !failed.is_empty() {
        return Err(failed.join("\n"));
    }
    if said.is_empty() {
        said.push("nothing is kept on this computer".to_owned());
    }
    Ok(said.join("\n"))
}

/// What a client that ends does with what it keeps, once nothing of it runs any more.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Leaving {
    /// It removes all of it.
    Forget,
    /// It moves it into this folder, and the program starts again.
    Move(PathBuf),
}

/// Whether another client is at `folder` beside this one, whose hold `held` is let go of to see it and
/// taken again.
pub fn is_shared(folder: &Path, held: &mut Option<std::sync::Arc<Held>>) -> bool {
    *held = None;
    let shared = alone(folder).is_err_and(|why| why.kind() == ErrorKind::ResourceBusy);
    *held = Held::on(folder).map(std::sync::Arc::new);
    shared
}

#[cfg(test)]
mod tests {
    use super::*;

    const PICTURE: &str = "cover/0123456789abcdef0123456789abcdef.png";
    const COPY: &str = "copied/00001700000000000000-12/00001700000000000001/a.txt";

    struct Folder(PathBuf);

    impl Folder {
        fn new(name: &str) -> Self {
            let name = format!("selkies-kept-{name}-{}", std::process::id());
            let path = std::env::temp_dir().join(name);
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("made");
            Self(path)
        }

        fn with(&self, files: &[&str]) -> &Self {
            for file in files {
                let path = self.0.join(file);
                fs::create_dir_all(path.parent().expect("a folder")).expect("made");
                fs::write(path, file).expect("written");
            }
            self
        }

        fn names(&self) -> Vec<String> {
            let mut names = names(&self.0);
            names.sort();
            names
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn the_local_folder_is_used_unless_only_the_roaming_one_was() {
        let top = Folder::new("profile");
        let part = |name: &str| Some(top.0.join(name));
        let found = || newest(part("roaming"), part("local"));
        let folder = |name: &str| Some(top.0.join(name).join(NAME));
        assert_eq!(found(), folder("local"), "a new user's");
        top.with(&["roaming/selkies-client/client.log"]);
        assert_eq!(found(), folder("local"), "nothing is kept in that one");
        top.with(&["roaming/selkies-client/vault.key"]);
        assert_eq!(found(), folder("roaming"));
        top.with(&["local/selkies-client/vault.key"]);
        assert_eq!(found(), folder("local"));
        assert_eq!(newest(None, None), None);
    }

    #[test]
    fn a_folder_beside_the_program_counts_where_it_is_the_users() {
        let top = Folder::new("beside");
        let (beside, profile) = (top.0.join(BESIDE), top.0.join("profile"));
        let yes = |_: &Path| Ok(());
        let no = |_: &Path| Err(io::Error::from(ErrorKind::PermissionDenied));
        let at = |is_ours: fn(&Path) -> io::Result<()>| {
            placed(Some(beside.clone()), Some(profile.clone()), is_ours)
        };
        let none = at(no);
        assert_eq!(none.folder.as_ref(), Some(&profile));
        assert_eq!(none.offered.as_ref(), Some(&beside));
        fs::create_dir(&beside).expect("made");
        assert_eq!(at(yes).folder.as_ref(), Some(&beside));
        assert_eq!(at(yes).offered, None);
        let refused = at(no);
        assert_eq!(refused.folder.as_ref(), Some(&profile));
        assert!(refused.refused.is_some_and(|(folder, _)| folder == beside));
        assert_eq!(placed(None, None, yes), Place::default());

        // On other systems the mark is a file beside it, which this reads as well.
        let mark = |file: &str, zone: &str| {
            let path = beside.join(file);
            fs::write(&path, "x").expect("written");
            let mark = format!("[ZoneTransfer]\r\nZoneId={zone}\r\nHostUrl=https://a.example/\r\n");
            fs::write(beside.join(format!("{file}:Zone.Identifier")), mark).expect("marked");
        };
        mark("client.log", "3");
        mark("vault.key", "2");
        assert_eq!(at(yes).folder.as_ref(), Some(&beside), "none that counts");
        for zone in ["3", "4"] {
            mark("tls_pins.json", zone);
            let refused = at(yes);
            assert_eq!(refused.folder.as_ref(), Some(&profile));
            let why = refused.refused.map(|(_, why)| why);
            assert_eq!(why, Some(Refused::Internet("tls_pins.json")));
        }
    }

    #[test]
    fn the_next_start_sweeps_what_a_killed_client_left_and_not_a_running_ones() {
        let left = [PICTURE, ".prefs.json.tmp.12", ".vault.enc.tmp.7"];
        let stays = [".other.tmp.12", "prefs.json", "printed/a.pdf", "vault.key"];
        let folder = Folder::new("swept");
        folder.with(&left).with(&stays);
        let first = Held::on(&folder.0).expect("held");
        assert_eq!(
            folder.names(),
            [
                ".other.tmp.12",
                "prefs.json",
                "printed",
                RUNNING,
                "vault.key"
            ]
        );
        folder.with(&left);
        let second = Held::on(&folder.0).expect("held beside the first");
        assert!(folder.0.join(PICTURE).is_file(), "the first shows it");
        drop(first);
        assert!(remove(&folder.0).is_err(), "the second runs");
        assert!(folder.0.join("vault.key").is_file());
        drop(second);
        let _third = Held::on(&folder.0).expect("held");
        assert!(!folder.0.join("cover").exists());
    }

    #[test]
    fn everything_of_the_clients_goes_and_nothing_of_the_users() {
        let folder = Folder::new("removed");
        folder.with(&FILES).with(&[PICTURE, COPY]);
        folder.with(&["prefs.json.damaged", ".prefs.json.tmp.3"]);
        fs::create_dir(folder.0.join(PRINTED)).expect("made");
        assert!(remove(&folder.0).expect("removed"));
        assert!(!folder.0.exists());
        assert!(remove(&folder.0).expect("there is none"));

        let users = [
            "copied/00001700000000000000/a.txt",
            "copied/holiday/a.jpg",
            "cover/0123.png",
            "cover/front.jpg",
            "printed/a.pdf",
            "prefs.json.old",
            "taxes.xlsx",
        ];
        folder.with(&FILES).with(&[PICTURE, COPY]).with(&users);
        drop(Held::on(&folder.0));
        assert!(!remove(&folder.0).expect("removed"));
        for file in users {
            assert!(folder.0.join(file).is_file(), "{file}");
        }
        assert!(!folder.0.join(PICTURE).exists());
        assert!(!folder.0.join("copied/00001700000000000000-12").exists());
        assert_eq!(
            folder.names(),
            ["copied", "cover", "prefs.json.old", PRINTED, "taxes.xlsx"]
        );
    }

    #[test]
    fn what_is_kept_moves_as_a_whole_or_stays() {
        let top = Folder::new("moved");
        let (from, to) = (top.0.join("from"), top.0.join("to"));
        top.with(&["from/vault.key", "from/prefs.json", "from/cover/7.txt"]);
        let running = Held::on(&from).expect("held");
        assert!(move_into(&from, &to).is_err(), "a client is at it");
        assert!(!to.exists());
        drop(running);
        move_into(&from, &to).expect("moved");
        assert_eq!(names(&from), ["cover"], "the user's file is in it");
        let mut moved = names(&to);
        moved.sort();
        assert_eq!(moved, ["prefs.json", "vault.key"]);
        assert_eq!(
            fs::read(to.join("vault.key")).expect("read"),
            b"from/vault.key"
        );

        top.with(&["from/vault.key"]);
        assert!(move_into(&from, &to).is_err(), "there is one already");
        assert!(from.join("vault.key").is_file());
        assert!(to.join("prefs.json").is_file());
    }

    #[test]
    fn a_client_sees_whether_it_is_alone() {
        let folder = Folder::new("alone");
        let mut held = Held::on(&folder.0).map(std::sync::Arc::new);
        assert!(!is_shared(&folder.0, &mut held));
        let other = Held::on(&folder.0);
        assert!(is_shared(&folder.0, &mut held));
        drop(other);
        assert!(!is_shared(&folder.0, &mut held));
        assert!(held.is_some());
    }
}
