/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Types and helpers every part of the server shares: display and client identities, roles,
//! the expansion of a configured path that starts at the home directory, and the search for a
//! program along `PATH`.

use std::ffi::OsStr;
#[cfg(target_os = "linux")]
use std::ffi::OsString;
use std::fmt;
#[cfg(target_os = "linux")]
use std::os::unix::ffi::{OsStrExt, OsStringExt};
#[cfg(target_os = "linux")]
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};

/// The display a page renders: `primary`, or the id a second display page was given.
pub type DisplayId = String;

/// The primary display's id.
pub const PRIMARY_DISPLAY: &str = "primary";

/// What a connection may do, from the threat model's principals: a shared viewer watches, a
/// collaborator also drives keyboard, mouse, and clipboard, a controller everything a
/// desktop user can.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Role {
    Viewer,
    Collaborator,
    Controller,
}

impl Role {
    /// The role a connection has by the token table's word for it, or a page's: a controller's for
    /// that name, a viewer's for any other.
    pub fn of(name: &str) -> Role {
        if name == "controller" {
            Role::Controller
        } else {
            Role::Viewer
        }
    }

    /// The role's wire name.
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Viewer => "viewer",
            Role::Collaborator => "collaborator",
            Role::Controller => "controller",
        }
    }
}

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The folder of this server's own files, `%LOCALAPPDATA%\Selkies`, made where missing and closed to
/// other accounts ([`selkies_winsec::files::state_dir`]). `None`, with the reason logged, where it
/// cannot be: what would go there is then not kept at all.
#[cfg(windows)]
pub fn state_dir() -> Option<PathBuf> {
    selkies_winsec::files::state_dir()
        .inspect_err(|error| log::error!(target: "main", "No state directory: {error}"))
        .ok()
}

/// `~` and `~/...` under `$HOME`, falling back to `$USERPROFILE` on Windows.
///
/// Any other path stays as written; see [`expand_user_in`]. Windows services and scheduled
/// tasks do not reliably provide `HOME`, but do provide the interactive user's profile.
pub fn expand_user(path: &str) -> PathBuf {
    #[cfg(windows)]
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"));
    #[cfg(target_os = "linux")]
    let home = std::env::var_os("HOME");
    expand_user_in(path, home.as_deref())
}

/// `~` and `~/...` under `home`, the shell's rule for a configured path.
///
/// `home` is taken as bytes, so a home directory that is not UTF-8 still expands; a trailing
/// `/` on it is dropped so `~/x` never doubles the separator, and an empty one leaves the
/// root. `~name` is another user's home, which the server never looks up, so it stays as
/// written, as does every path when `home` is unset.
pub fn expand_user_in(path: &str, home: Option<&OsStr>) -> PathBuf {
    let rest = match path.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => rest,
        _ => return PathBuf::from(path),
    };
    let Some(home) = home else {
        return PathBuf::from(path);
    };
    #[cfg(target_os = "linux")]
    {
        let mut bytes = home.as_bytes().to_vec();
        while bytes.last() == Some(&b'/') {
            bytes.pop();
        }
        bytes.extend_from_slice(rest.as_bytes());
        if bytes.is_empty() {
            bytes.push(b'/');
        }
        PathBuf::from(OsString::from_vec(bytes))
    }
    #[cfg(windows)]
    {
        let home = home.to_string_lossy();
        let path = format!("{}{rest}", home.trim_end_matches(['/', '\\']));
        PathBuf::from(if path.is_empty() { "/" } else { &path })
    }
}

/// The first file `name` names in a directory of `search_path`, a list [`std::env::split_paths`]
/// reads as `PATH` is on this platform, that `wanted` accepts.
///
/// Only an absolute directory free of `..` is searched: an empty or relative entry, which
/// `execvp` resolves against the working directory, is passed over, as Go's `exec.LookPath`
/// refuses one, since a program is not to be found wherever the process happens to stand.
///
/// # Arguments
/// * `search_path` - The directories, separated as `PATH` is on this platform.
/// * `name` - The file's name in each directory.
/// * `wanted` - Whether a candidate, given its path and metadata, is the one sought.
///
/// # Returns
/// The path of the first candidate `wanted` accepts, or `None`.
pub fn find_on_search_path(
    search_path: &OsStr,
    name: &str,
    wanted: impl Fn(&Path, &std::fs::Metadata) -> bool,
) -> Option<PathBuf> {
    for dir in std::env::split_paths(search_path) {
        if !dir.is_absolute() || dir.components().any(|c| c == Component::ParentDir) {
            continue;
        }
        let candidate = dir.join(name);
        if std::fs::metadata(&candidate).is_ok_and(|metadata| wanted(&candidate, &metadata)) {
            return Some(candidate);
        }
    }
    None
}

/// Whether a file found on a search path is a program: a regular file, with an execute bit where
/// the system's files have one.
pub fn is_program(_: &Path, metadata: &std::fs::Metadata) -> bool {
    #[cfg(target_os = "linux")]
    {
        metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(windows)]
    {
        metadata.is_file()
    }
}

/// The first program `name` names on `PATH` ([`find_on_search_path`], [`is_program`]).
pub fn program_on_path(name: &str) -> Option<PathBuf> {
    find_on_search_path(&std::env::var_os("PATH")?, name, is_program)
}

/// The first executable `name` resolves to: as given when it carries a directory, else in an
/// absolute directory of `PATH` ([`program_on_path`]).
pub fn which(name: &str) -> Option<PathBuf> {
    if name.contains(std::path::is_separator) {
        let path = PathBuf::from(name);
        return std::fs::metadata(&path)
            .is_ok_and(|metadata| is_program(&path, &metadata))
            .then_some(path);
    }
    program_on_path(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn expand(path: &str, home: &str) -> PathBuf {
        expand_user_in(path, Some(OsStr::new(home)))
    }

    #[test]
    fn a_tilde_path_lands_under_the_home_directory() {
        assert_eq!(expand("~", "/home/u"), PathBuf::from("/home/u"));
        assert_eq!(
            expand("~/Desktop", "/home/u"),
            PathBuf::from("/home/u/Desktop")
        );
    }

    #[test]
    fn a_trailing_slash_on_home_does_not_double_the_separator() {
        assert_eq!(expand("~/x", "/home/u/"), PathBuf::from("/home/u/x"));
        assert_eq!(expand("~", "/"), PathBuf::from("/"));
    }

    #[test]
    fn an_empty_home_leaves_the_root() {
        assert_eq!(expand("~/x", ""), PathBuf::from("/x"));
        assert_eq!(expand("~", ""), PathBuf::from("/"));
    }

    #[test]
    fn another_users_home_and_plain_paths_stay_as_written() {
        assert_eq!(expand("~other/x", "/home/u"), PathBuf::from("~other/x"));
        assert_eq!(expand("/srv/files", "/home/u"), PathBuf::from("/srv/files"));
        assert_eq!(expand("rel/~/x", "/home/u"), PathBuf::from("rel/~/x"));
    }

    #[test]
    fn an_unset_home_leaves_the_path_as_written() {
        assert_eq!(expand_user_in("~/x", None), PathBuf::from("~/x"));
    }

    /// Non-UTF-8 paths are the Unix byte interface's contract.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_home_that_is_not_utf8_still_expands() {
        let home = OsStr::from_bytes(b"/home/\xff");
        let expanded = expand_user_in("~/x", Some(home));
        assert_eq!(expanded.as_os_str().as_bytes(), b"/home/\xff/x");
    }

    /// A program in a relative or empty `PATH` entry, the working directory's, is passed over,
    /// as is one through `..`, and the one in an absolute directory is found.
    #[test]
    fn a_search_path_takes_absolute_directories_alone() {
        if crate::http::testing::rerun_alone(
            "core::tests::a_search_path_takes_absolute_directories_alone",
        ) {
            return;
        }
        let cwd = tempfile::tempdir().unwrap();
        let absolute = tempfile::tempdir().unwrap();
        for dir in [
            cwd.path().to_path_buf(),
            cwd.path().join("bin"),
            absolute.path().to_path_buf(),
        ] {
            std::fs::create_dir_all(&dir).unwrap();
            let program = dir.join("prog");
            std::fs::write(&program, "#!/bin/sh\n").unwrap();
            #[cfg(target_os = "linux")]
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::env::set_current_dir(cwd.path()).unwrap();
        let name = absolute.path().file_name().unwrap().to_str().unwrap();
        let through_parent = absolute.path().join("..").join(name);
        let search = std::env::join_paths([
            PathBuf::from("bin"),
            PathBuf::new(),
            through_parent,
            absolute.path().to_path_buf(),
        ])
        .unwrap();
        assert_eq!(
            find_on_search_path(OsStr::new(&search), "prog", is_program),
            Some(absolute.path().join("prog"))
        );
        let relative_alone = std::env::join_paths([PathBuf::from("bin"), PathBuf::new()]).unwrap();
        assert_eq!(
            find_on_search_path(OsStr::new(&relative_alone), "prog", is_program),
            None
        );
        assert_eq!(
            find_on_search_path(
                OsStr::new(&absolute.path().display().to_string()),
                "missing",
                is_program
            ),
            None
        );
    }
}
