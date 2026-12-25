/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What a route does in a directory it holds: every act names its entry relative to the [`Handle`]
//! and follows no link, so a directory renamed or replaced since it was opened redirects nothing.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io;

use crate::{FileRoot, Handle, Pinned, os};

/// What an entry is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    File,
    Directory,
    /// A link, a FIFO, a device, or a socket.
    Other,
}

/// What a directory says of an entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Status {
    pub kind: Kind,
    pub size: u64,
    /// When it was last written: seconds since the Unix epoch, and the nanoseconds past them.
    pub mtime: (i64, u32),
    /// The permission bits, `0o644` where the system has none.
    pub mode: u32,
}

/// An entry of [`FileRoot::listing`] with its status or why it cannot be asked for it, or why the
/// directory did not give the entry.
pub type Listed = io::Result<(OsString, io::Result<Status>)>;

/// Every entry of `dir` with its status, a link's its own. An entry gone before it is asked for is
/// left out.
pub fn entries(dir: &Handle) -> io::Result<impl Iterator<Item = (OsString, Status)>> {
    os::entries(dir)
}

impl FileRoot {
    /// Every entry of `dir`, a directory under this root, as a listing shows it: a link has the
    /// status of what it leads to where that is at or under the root, and its own where it leads
    /// out, so no listing tells the kind, size, or date of a file no route would serve.
    pub fn listing(&self, dir: &Handle) -> io::Result<impl Iterator<Item = Listed>> {
        os::listing(self, dir)
    }

    /// [`FileRoot::listing`] of a pinned directory.
    pub fn pinned_listing(&self, dir: &Pinned) -> io::Result<impl Iterator<Item = Listed>> {
        self.listing(&dir.fd)
    }
}

/// The directory `name` in `dir`, to list or go on from.
pub fn open_directory(dir: &Handle, name: &OsStr) -> io::Result<Handle> {
    os::open_child_dir(dir, name)
}

/// The regular file `name` in `dir`, to read, with its status. Anything else is `InvalidInput`,
/// found without waiting for what writes a FIFO.
pub fn open_file(dir: &Handle, name: &OsStr) -> io::Result<(File, Status)> {
    os::open_file(dir, name)
}

/// Make the directory `name` in `dir`; a name already taken is `AlreadyExists`.
pub fn make_directory(dir: &Handle, name: &str) -> io::Result<()> {
    os::make_dir(dir, name)
}

/// Create the file `name` in `dir`, to write; a name already taken is `AlreadyExists`.
pub fn create_file(dir: &Handle, name: &str) -> io::Result<File> {
    os::create_file(dir, name)
}

/// Open the file `name` in `dir`, to append to.
pub fn append_file(dir: &Handle, name: &str) -> io::Result<File> {
    os::append_file(dir, name)
}

/// The size of `name` in `dir`.
pub fn size(dir: &Handle, name: &str) -> io::Result<u64> {
    os::size(dir, name)
}

/// Give the finished file `staged` the name `dest`, both in `dir`, replacing the file there.
///
/// On Linux `staged` first takes the permission bits of the file it replaces, so an executable
/// script stays executable and a private file private. A destination that is new, no regular file,
/// or another account's leaves it as it was created, and the set-ID and sticky bits are never
/// carried: a file another account planted under the name must not leave this one writable by it, or
/// a set-ID program of this user's that it can run. On Windows it keeps what it inherits from the
/// directory.
pub fn replace_file(dir: &Handle, staged: &str, dest: &str) -> io::Result<()> {
    os::replace_file(dir, staged, dest)
}

/// Remove the file `name` from `dir`.
pub fn remove_file(dir: &Handle, name: &str) -> io::Result<()> {
    os::remove_child(dir, name)
}
