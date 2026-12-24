/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The descriptor walk on Linux: `openat` from one directory to the next, and `/proc/self/fd`, the
//! kernel's own record of what a descriptor holds.

use std::ffi::OsStr;
use std::io;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use nix::errno::Errno;
use nix::fcntl::{OFlag, open, openat};
use nix::sys::stat::{Mode, SFlag, fstat, mkdirat};
use nix::unistd::{UnlinkatFlags, unlinkat};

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
/// missing.
pub(crate) fn open_dir(dir: &Handle, name: &str, create: bool) -> io::Result<Handle> {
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
