/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The descriptor walk on Linux: `openat` from one directory to the next, and `/proc/self/fd`, the
//! kernel's own record of what a descriptor holds.

use std::ffi::{OsStr, OsString};
use std::fs::{File, Metadata};
use std::io;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use nix::errno::Errno;
use nix::fcntl::{AtFlags, OFlag, open, openat, renameat};
use nix::sys::stat::{FchmodatFlags, FileStat, Mode, SFlag, fchmodat, fstat, fstatat, mkdirat};
use nix::unistd::{UnlinkatFlags, geteuid, unlinkat};

use crate::dir::{Kind, Listed, Status};
use crate::{FileRoot, realpath};

/// An open directory or entry.
pub type Handle = OwnedFd;

/// What parts the components of a path a request names.
pub(crate) const SEPARATORS: &[char] = &['/'];

const READ_DIR: OFlag = OFlag::O_RDONLY
    .union(OFlag::O_DIRECTORY)
    .union(OFlag::O_CLOEXEC);
const PIN_DIR: OFlag = OFlag::O_PATH
    .union(OFlag::O_DIRECTORY)
    .union(OFlag::O_CLOEXEC);

/// Whether `part` is one name component.
pub(crate) fn is_name(part: &str) -> bool {
    !matches!(part, "" | "." | "..") && !part.contains('/')
}

/// Whether `resolved` is `base` or under it (`FileRoot::within`).
pub(crate) fn within(base: &Path, resolved: &Path) -> bool {
    let base = base.as_os_str().as_bytes();
    let candidate = resolved.as_os_str().as_bytes();
    if candidate == base {
        return true;
    }
    let mut prefix = base.to_vec();
    if prefix.last() != Some(&b'/') {
        prefix.push(b'/');
    }
    candidate.starts_with(&prefix)
}

/// Whether the links on a path may be followed to see where it leads: no link here reaches another
/// machine by itself.
pub(crate) fn stays_here(_base: &Path, _path: &Path) -> io::Result<()> {
    Ok(())
}

/// Where a descriptor's open really landed.
pub(crate) fn landed(fd: &Handle) -> io::Result<PathBuf> {
    std::fs::read_link(proc_path(fd))
}

pub(crate) fn proc_path(fd: &Handle) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", fd.as_raw_fd()))
}

/// The root, to read or make entries in.
pub(crate) fn open_root(base: &Path) -> io::Result<Handle> {
    Ok(open(base, READ_DIR, Mode::empty())?)
}

/// The directory `name` in `dir`, following a link, made first where `create` asks and it is
/// missing. `_base` is the root it is under, which only Windows asks for.
pub(crate) fn open_dir(_base: &Path, dir: &Handle, name: &str, create: bool) -> io::Result<Handle> {
    match openat(dir.as_fd(), name, READ_DIR, Mode::empty()) {
        Err(Errno::ENOENT) if create => {
            match mkdirat(dir.as_fd(), name, Mode::from_bits_truncate(0o777)) {
                Ok(()) | Err(Errno::EEXIST) => {}
                Err(e) => return Err(e.into()),
            }
            Ok(openat(dir.as_fd(), name, READ_DIR, Mode::empty())?)
        }
        opened => Ok(opened?),
    }
}

/// The root, held without the right to read it.
pub(crate) fn pin_root(base: &Path) -> io::Result<Handle> {
    Ok(open(base, PIN_DIR, Mode::empty())?)
}

/// The directory `name` in `dir`, held without the right to read it; a link is refused.
pub(crate) fn pin_dir(dir: &Handle, name: &OsStr) -> io::Result<Handle> {
    let flags = PIN_DIR | OFlag::O_NOFOLLOW;
    Ok(openat(dir.as_fd(), name, flags, Mode::empty())?)
}

/// The entry `name` in `dir`, held without reading it: a link as the link.
///
/// `O_PATH` reads nothing, so a FIFO is held without waiting for a writer and a file that cannot
/// be read is held without reading it, and each is answered as its path was.
pub(crate) fn pin_entry(dir: &Handle, name: &OsStr) -> io::Result<Handle> {
    let flags = OFlag::O_PATH | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
    Ok(openat(dir.as_fd(), name, flags, Mode::empty())?)
}

/// Whether a pinned entry is a regular file, and its size; a link is refused (`ELOOP`).
pub(crate) fn status(entry: &Handle) -> io::Result<(bool, u64)> {
    let stat = fstat(entry)?;
    let kind = SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT;
    if kind == SFlag::S_IFLNK {
        return Err(Errno::ELOOP.into());
    }
    Ok((
        kind == SFlag::S_IFREG,
        u64::try_from(stat.st_size).unwrap_or(0),
    ))
}

/// Open a pinned entry for reading.
pub(crate) fn reopen(entry: &Handle) -> io::Result<std::fs::File> {
    std::fs::File::open(proc_path(entry))
}

/// Remove the file `name` from `dir`, which a pin of it held as `_entry`.
pub(crate) fn remove(dir: &Handle, name: &OsStr, _entry: &Handle) -> io::Result<()> {
    Ok(unlinkat(dir.as_fd(), name, UnlinkatFlags::NoRemoveDir)?)
}

/// The kind of a status.
fn kind(st: &FileStat) -> SFlag {
    SFlag::from_bits_truncate(st.st_mode) & SFlag::S_IFMT
}

fn status_of(st: &FileStat) -> Status {
    let kind = kind(st);
    Status {
        kind: if kind == SFlag::S_IFREG {
            Kind::File
        } else if kind == SFlag::S_IFDIR {
            Kind::Directory
        } else {
            Kind::Other
        },
        size: u64::try_from(st.st_size).unwrap_or(0),
        mtime: (st.st_mtime, u32::try_from(st.st_mtime_nsec).unwrap_or(0)),
        mode: st.st_mode & 0o777,
    }
}

fn status_of_metadata(st: &Metadata) -> Status {
    Status {
        kind: if st.is_file() {
            Kind::File
        } else if st.is_dir() {
            Kind::Directory
        } else {
            Kind::Other
        },
        size: st.len(),
        mtime: (st.mtime(), u32::try_from(st.mtime_nsec()).unwrap_or(0)),
        mode: st.mode() & 0o777,
    }
}

/// Every entry of `dir` with its `lstat`.
pub(crate) fn entries(dir: &Handle) -> io::Result<impl Iterator<Item = (OsString, Status)>> {
    let listing = std::fs::read_dir(proc_path(dir))?;
    Ok(listing.flatten().filter_map(move |entry| {
        let name = entry.file_name();
        let st = fstatat(dir.as_fd(), name.as_os_str(), AtFlags::AT_SYMLINK_NOFOLLOW).ok()?;
        Some((name, status_of(&st)))
    }))
}

/// Every entry of `dir`, a link followed where it stays under `root`.
pub(crate) fn listing(root: &FileRoot, dir: &Handle) -> io::Result<impl Iterator<Item = Listed>> {
    let listing = std::fs::read_dir(proc_path(dir))?;
    Ok(listing.map(move |entry| {
        let entry = entry?;
        let path = entry.path();
        let status = std::fs::symlink_metadata(&path).and_then(|own| {
            if own.file_type().is_symlink() && !root.within(&realpath(&path)) {
                return Ok(status_of_metadata(&own));
            }
            Ok(status_of_metadata(&std::fs::metadata(&path)?))
        });
        Ok((entry.file_name(), status))
    }))
}

/// The directory `name` in `dir`, no link followed.
pub(crate) fn open_child_dir(dir: &Handle, name: &OsStr) -> io::Result<Handle> {
    let flags = READ_DIR | OFlag::O_NOFOLLOW;
    Ok(openat(dir.as_fd(), name, flags, Mode::empty())?)
}

/// The regular file `name` in `dir`, no link followed and no writer of a FIFO waited for.
pub(crate) fn open_file(dir: &Handle, name: &OsStr) -> io::Result<(File, Status)> {
    let flags = OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC;
    let fd = openat(dir.as_fd(), name, flags, Mode::empty())?;
    let status = status_of(&fstat(&fd)?);
    if status.kind != Kind::File {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok((File::from(fd), status))
}

/// Make the directory `name` in `dir`.
pub(crate) fn make_dir(dir: &Handle, name: &str) -> io::Result<()> {
    Ok(mkdirat(dir.as_fd(), name, Mode::from_bits_truncate(0o777))?)
}

fn open_to_write(dir: &Handle, name: &str, how: OFlag) -> io::Result<File> {
    let flags = OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC | how;
    let mode = Mode::from_bits_truncate(0o644);
    Ok(File::from(openat(dir.as_fd(), name, flags, mode)?))
}

/// Create the file `name` in `dir`.
pub(crate) fn create_file(dir: &Handle, name: &str) -> io::Result<File> {
    open_to_write(dir, name, OFlag::O_EXCL)
}

/// Open the file `name` in `dir` to append to.
pub(crate) fn append_file(dir: &Handle, name: &str) -> io::Result<File> {
    open_to_write(dir, name, OFlag::O_APPEND)
}

/// The size of `name` in `dir`.
pub(crate) fn size(dir: &Handle, name: &str) -> io::Result<u64> {
    let st = fstatat(dir.as_fd(), name, AtFlags::AT_SYMLINK_NOFOLLOW)?;
    Ok(u64::try_from(st.st_size).unwrap_or(0))
}

/// Give `staged` the permission bits of `dest` where that is a regular file of `euid`'s
/// ([`crate::dir::replace_file`]). A mode that cannot be set stays as it was.
fn carry_mode(dir: &Handle, staged: &str, dest: &str, euid: u32) {
    let Ok(st) = fstatat(dir.as_fd(), dest, AtFlags::AT_SYMLINK_NOFOLLOW) else {
        return;
    };
    if kind(&st) == SFlag::S_IFREG && st.st_uid == euid {
        let mode = Mode::from_bits_truncate(st.st_mode & 0o777);
        if let Err(e) = fchmodat(dir.as_fd(), staged, mode, FchmodatFlags::FollowSymlink) {
            log::debug!(target: "server", "Could not carry the mode of {dest} onto the staged upload: {e}");
        }
    }
}

/// Rename `staged` onto `dest`, both in `dir`, the mode of the file replaced carried over.
pub(crate) fn replace_file(dir: &Handle, staged: &str, dest: &str) -> io::Result<()> {
    carry_mode(dir, staged, dest, geteuid().as_raw());
    Ok(renameat(dir.as_fd(), staged, dir.as_fd(), dest)?)
}

/// Remove the file `name` from `dir`.
pub(crate) fn remove_child(dir: &Handle, name: &str) -> io::Result<()> {
    Ok(unlinkat(dir.as_fd(), name, UnlinkatFlags::NoRemoveDir)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn carried(dest_mode: u32, foreign: bool) -> u32 {
        let scratch = tempfile::tempdir().unwrap();
        for (name, mode) in [("dest", dest_mode), ("staging", 0o644)] {
            let path = scratch.path().join(name);
            std::fs::write(&path, b"").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        }
        let dir = Handle::from(File::open(scratch.path()).unwrap());
        let euid = geteuid().as_raw() + u32::from(foreign);
        carry_mode(&dir, "staging", "dest", euid);
        let staged = std::fs::metadata(scratch.path().join("staging")).unwrap();
        staged.permissions().mode() & 0o7777
    }

    #[test]
    fn a_replacement_takes_the_mode_of_this_users_own_file_and_no_set_id_bit() {
        assert_eq!(carried(0o755, false), 0o755);
        assert_eq!(carried(0o600, false), 0o600);
        assert_eq!(carried(0o4755, false), 0o755);
        assert_eq!(carried(0o666, true), 0o644);
    }
}
