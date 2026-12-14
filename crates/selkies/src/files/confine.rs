/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Confinement of every path a request names to its root: the string check, the confined path
//! it yields, and the descriptor act.
//!
//! [`FileRoot::resolve_file_path`] is the check a static path analyzer follows: a canonicalize-
//! then-prefix comparison that refuses traversal, a leaf symlink out of the tree, and a sibling
//! whose name merely extends the root's. What it resolves to is a [`Confined`], which nothing else
//! makes, so a route acts on a path a request names through the check or not at all. The routes
//! that create, list, and pack do not act on that path either: [`FileRoot::open_dir_fd`] walks the
//! components through directory descriptors, opening each relative to the one before and verifying
//! where it landed from the descriptor itself (`/proc/self/fd` on Linux, the handle's normalized
//! final name on Windows), and the act is named through the held descriptor. A name swapped after
//! the open cannot change that object. An in-tree link stays what it always was, a link the manager
//! follows the way the resolved path did.
//!
//! The routes that hand a file out (the index's download and listing, a printed document, a
//! catalog icon, and the web client) and the recording act on the canonical path the check
//! resolved, by descriptor: [`FileRoot::pin`] walks it from the root without following a link,
//! since the canonical path holds none, and opens its entry without following one either. On Linux
//! this is `O_PATH` and `O_NOFOLLOW`; on Windows it is a native handle opened relative to its
//! parent with reparse processing disabled. What the check answered for is what they serve, list,
//! take, or record into ([`Pinned`], [`FileRoot::pin_parent`]).

#![cfg_attr(
    target_os = "linux",
    expect(
        clippy::disallowed_methods,
        reason = "the confinement, where the request-facing modules name a path to the filesystem"
    )
)]

use std::ffi::OsStr;
use std::fmt;
use std::fs::Metadata;
use std::io;
use std::path::{Component, Path, PathBuf};

#[cfg(target_os = "linux")]
use nix::errno::Errno;
#[cfg(target_os = "linux")]
use nix::fcntl::{OFlag, open, openat};
#[cfg(target_os = "linux")]
use nix::sys::stat::{Mode, SFlag, fstat, mkdirat};
#[cfg(target_os = "linux")]
use nix::unistd::{UnlinkatFlags, unlinkat};
#[cfg(target_os = "linux")]
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
#[cfg(target_os = "linux")]
use std::os::unix::ffi::OsStrExt;
#[cfg(target_os = "linux")]
use std::os::unix::fs::MetadataExt;

/// An open directory or pinned object a confinement act names through: a native descriptor, or
/// the canonical path on a platform where this crate has no native descriptor backend.
#[cfg(target_os = "linux")]
pub type DirFd = OwnedFd;
/// An open Windows directory or file object whose native path can be queried by handle.
#[cfg(target_os = "windows")]
pub type DirFd = std::fs::File;
/// The canonical path where no native descriptor backend exists.
#[cfg(not(any(target_os = "linux", target_os = "windows")))]
pub type DirFd = PathBuf;

/// The most entries the file manager's JSON listing returns for one folder: a folder past it
/// is refused rather than listed in part, and no request can make the server stat and
/// serialize an unbounded directory.
pub const FILE_LISTING_MAX_ENTRIES: usize = 50_000;

/// A component of a file-manager path resolved outside the root while the descriptor walk was
/// following it: the refusal the resolved string path gives statically, raised for the one case
/// that path cannot see, a symlink planted or swapped into the name space between the path's
/// validation and the act on it.
#[derive(Debug)]
pub enum WalkError {
    /// The named component led out of the root.
    Escape(String),
    /// The walk failed on the filesystem: a missing component, one that is not a directory.
    Io(io::Error),
}

impl fmt::Display for WalkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WalkError::Escape(part) => write!(f, "{part:?} resolves outside the file-manager root"),
            WalkError::Io(e) => e.fmt(f),
        }
    }
}

impl From<io::Error> for WalkError {
    fn from(e: io::Error) -> Self {
        WalkError::Io(e)
    }
}

#[cfg(target_os = "linux")]
impl From<nix::Error> for WalkError {
    fn from(e: nix::Error) -> Self {
        WalkError::Io(io::Error::from(e))
    }
}

/// Split a root-relative path into its name components, or `None` when it escapes the root.
///
/// Empty and `.` components are dropped, and a `..` surviving the normalization is the escape;
/// a path that normalizes to nothing is no components, which is the root itself. A NUL byte
/// names nothing on the filesystem and is refused with the escapes, rather than failing the
/// calls that would see it. Off Linux the backslash is a separator too, so a path is split on
/// both there and no `..` survives inside what one OS calls a single component.
pub fn file_parts(rel: &str) -> Option<Vec<String>> {
    if rel.contains('\0') {
        return None;
    }
    let rel = rel.trim_matches(|c| c == '/' || c == '\\');
    #[cfg(target_os = "linux")]
    let components = rel.split('/');
    #[cfg(not(target_os = "linux"))]
    let components = rel.split(['/', '\\']);
    let mut parts: Vec<&str> = Vec::new();
    for component in components {
        match component {
            "" | "." => {}
            ".." => match parts.last() {
                Some(&last) if last != ".." => {
                    parts.pop();
                }
                _ => parts.push(".."),
            },
            name => parts.push(name),
        }
    }
    if !rel.is_empty() && parts.contains(&"..") {
        return None;
    }
    Some(parts.into_iter().map(str::to_owned).collect())
}

/// `path` with every symlink of its existing prefix resolved and the missing tail appended as
/// written, so a path that need not exist still resolves. A path that exists is
/// `std::fs::canonicalize`'s answer.
pub fn realpath(path: &Path) -> PathBuf {
    if let Ok(resolved) = std::fs::canonicalize(path) {
        return resolved;
    }
    let mut tail: Vec<&OsStr> = Vec::new();
    let mut head = path;
    loop {
        if let Ok(resolved) = std::fs::canonicalize(head) {
            let mut out = resolved;
            for part in tail.iter().rev() {
                out.push(part);
            }
            return out;
        }
        match (head.parent(), head.file_name()) {
            (Some(parent), Some(name)) => {
                tail.push(name);
                head = parent;
            }
            _ => return std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf()),
        }
    }
}

/// A file's modification time as `(seconds, nanoseconds)`: the stat field pair on Linux,
/// the standard library's instant off it, where the metadata serves no stat fields.
pub fn mtime_pair(st: &Metadata) -> (i64, i64) {
    #[cfg(target_os = "linux")]
    {
        (st.mtime(), st.mtime_nsec())
    }
    #[cfg(not(target_os = "linux"))]
    {
        st.modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or((0, 0), |d| {
                (d.as_secs() as i64, i64::from(d.subsec_nanos()))
            })
    }
}

/// Where a descriptor's open really landed, from the kernel's record of it.
#[cfg(target_os = "linux")]
pub fn fd_path(fd: &OwnedFd) -> io::Result<PathBuf> {
    std::fs::read_link(format!("/proc/self/fd/{}", fd.as_raw_fd()))
}

/// A canonical path at or under a [`FileRoot`], as its confinement resolved a request's path.
/// The confinement alone makes one, so what takes it cannot be handed a path no root checked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Confined(PathBuf);

impl Confined {
    /// The path.
    pub fn as_path(&self) -> &Path {
        &self.0
    }
}

/// The entry a [`Confined`] path named when [`FileRoot::pin`] opened it, held by descriptor, so
/// a name swapped since cannot change what the route acts on.
///
/// On Linux the descriptor is `O_PATH`: pinning reads nothing, so it needs no permission the path's
/// lookup did not, and acts that take a path use [`Pinned::proc_path`]. On Windows the descriptor
/// is a native read handle obtained relative to its pinned parent, with reparse processing
/// disabled; [`Pinned::open_file`] clones that handle and [`Pinned::metadata`] measures the same
/// object, never a path looked up again.
#[derive(Debug)]
pub struct Pinned {
    path: Confined,
    fd: DirFd,
    /// The directory the entry was opened in; `None` for the root itself.
    dir: Option<DirFd>,
    #[cfg(target_os = "linux")]
    kind: SFlag,
    #[cfg(not(target_os = "linux"))]
    meta: Metadata,
    size: u64,
}

impl Pinned {
    /// The canonical path the check resolved: the name the entry is typed and offered by.
    pub fn as_path(&self) -> &Path {
        self.path.as_path()
    }

    /// Whether the entry was a regular file when it was pinned.
    pub fn is_file(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            self.kind == SFlag::S_IFREG
        }
        #[cfg(not(target_os = "linux"))]
        {
            self.meta.is_file()
        }
    }

    /// The entry's size when it was pinned.
    pub fn size(&self) -> u64 {
        self.size
    }

    /// Open the pinned object for reading without resolving its request name again. Windows
    /// duplicates the held native handle; elsewhere this opens the descriptor path below.
    pub fn open_file(&self) -> io::Result<std::fs::File> {
        #[cfg(target_os = "windows")]
        {
            let mut file = self.fd.try_clone()?;
            if self.is_file() {
                std::io::Seek::seek(&mut file, std::io::SeekFrom::Start(0))?;
            }
            Ok(file)
        }
        #[cfg(not(target_os = "windows"))]
        {
            std::fs::File::open(self.proc_path())
        }
    }

    /// Measure the pinned object itself, rather than the name it originally had.
    pub fn metadata(&self) -> io::Result<Metadata> {
        #[cfg(target_os = "windows")]
        {
            self.fd.metadata()
        }
        #[cfg(not(target_os = "windows"))]
        {
            std::fs::metadata(self.proc_path())
        }
    }

    /// The descriptor's filesystem path off Windows: `/proc/self/fd/N` on Linux, and the native
    /// fallback path on a platform without a descriptor backend. Windows has no equivalent;
    /// callers there use [`Pinned::open_file`] and [`Pinned::metadata`].
    #[cfg(not(target_os = "windows"))]
    pub fn proc_path(&self) -> PathBuf {
        #[cfg(target_os = "linux")]
        {
            PathBuf::from(format!("/proc/self/fd/{}", self.fd.as_raw_fd()))
        }
        #[cfg(not(any(target_os = "linux", target_os = "windows")))]
        {
            self.fd.clone()
        }
    }

    /// Remove the entry's name from the directory it was opened in. The Windows implementation
    /// marks the no-follow child opened through the held parent for deletion and returns the
    /// native outcome; it never removes by the canonical path.
    pub fn remove_file(&self) -> io::Result<()> {
        #[cfg(target_os = "linux")]
        {
            let (Some(dir), Some(leaf)) = (&self.dir, self.path.as_path().file_name()) else {
                return Err(io::ErrorKind::InvalidInput.into());
            };
            Ok(unlinkat(dir.as_fd(), leaf, UnlinkatFlags::NoRemoveDir)?)
        }
        #[cfg(target_os = "windows")]
        {
            let (Some(dir), Some(leaf)) = (&self.dir, self.path.as_path().file_name()) else {
                return Err(io::ErrorKind::InvalidInput.into());
            };
            super::windows::try_remove_file(dir, leaf)
        }
        #[cfg(not(any(target_os = "linux", target_os = "windows")))]
        {
            let (Some(dir), Some(leaf)) = (&self.dir, self.path.as_path().file_name()) else {
                return Err(io::ErrorKind::InvalidInput.into());
            };
            std::fs::remove_file(dir.join(leaf))
        }
    }
}

/// A root directory and the confinement of every path named under it: the file manager, the
/// print spool, the apps catalog's icons, and the web client.
#[derive(Clone, Debug)]
pub struct FileRoot {
    base: PathBuf,
}

impl FileRoot {
    /// The root at `base`, already canonical (`realpath`).
    pub fn new(base: PathBuf) -> Self {
        FileRoot { base }
    }

    /// The root directory.
    pub fn base(&self) -> &Path {
        &self.base
    }

    /// Whether a resolved path sits at or under the root: the root itself, or one whose text
    /// starts with the root's followed by the separator, so a sibling whose name extends the
    /// root's is not read as inside it. A root of `/` is a prefix that already ends in one.
    pub fn within(&self, resolved: &Path) -> bool {
        #[cfg(target_os = "linux")]
        {
            let base = self.base.as_os_str().as_bytes();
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
        // Off Linux the candidates arrive as `final_path` spellings (verbatim
        // `\\?\C:\...`) while the root is the configured path: compare both normalized
        // -- verbatim prefixes stripped, separators unified, case folded -- at a
        // separator boundary, so a sibling extending the root's name is not inside it.
        #[cfg(not(target_os = "linux"))]
        {
            fn normalized(path: &Path) -> String {
                let mut text = path.to_string_lossy().replace('\\', "/").to_lowercase();
                for prefix in ["//?/", "//./", "/??/"] {
                    if let Some(rest) = text.strip_prefix(prefix) {
                        text = rest.to_string();
                        break;
                    }
                }
                if let Some(rest) = text.strip_prefix("unc/") {
                    text = format!("//{rest}");
                }
                text.trim_end_matches('/').to_string()
            }
            let base = normalized(&self.base);
            let candidate = normalized(resolved);
            candidate == base || candidate.starts_with(&format!("{base}/"))
        }
    }

    /// Resolve a root-relative path to its canonical path at or under the root, or `None` when
    /// it escapes. An empty path resolves to the root itself, which browse may name and the
    /// routes that act refuse.
    ///
    /// The confinement is the canonicalize-then-prefix comparison the static path checker
    /// recognizes: the parent of the leaf is canonicalized, and both it and the canonical leaf
    /// must sit at or under the root. The file manager's routes that create, list, and pack
    /// act on a descriptor instead: they open the directory through [`FileRoot::open_dir_fd`]
    /// and [`FileRoot::open_resolved_fd`], whose descriptor holds the object this check
    /// validated.
    pub fn resolve_file_path(&self, rel: &str) -> Option<Confined> {
        let parts = file_parts(rel)?;
        #[cfg(target_os = "windows")]
        if parts
            .iter()
            .any(|part| super::windows::validate_leaf(OsStr::new(part)).is_err())
        {
            return None;
        }
        let Some((leaf, dirs)) = parts.split_last() else {
            return Some(Confined(self.base.clone()));
        };
        let mut parent = self.base.clone();
        for dir in dirs {
            parent.push(dir);
        }
        let parent = realpath(&parent);
        let resolved = realpath(&parent.join(leaf));
        if !self.within(&parent) || !self.within(&resolved) {
            return None;
        }
        #[cfg(test)]
        seam::after_check(&resolved);
        Some(Confined(resolved))
    }

    /// [`FileRoot::resolve_file_path`] for a name directly in the root: `None` for anything
    /// that is not one name component as written.
    pub fn resolve_name(&self, name: &str) -> Option<Confined> {
        if file_parts(name)? != [name] {
            return None;
        }
        self.resolve_file_path(name)
    }

    /// Open the directory `parts` names under the root as a descriptor, descending one
    /// component per `openat`, each named relative to the descriptor before it and verified
    /// from the descriptor it opened to rather than by the name it went in under.
    ///
    /// A symlinked component is followed the way the resolved string path followed it, and
    /// what makes that safe where the string was not is the verification: `/proc/self/fd`
    /// names where each open really landed. A component that resolves outside the root,
    /// planted before the walk or in the instant of it, ends the walk with
    /// [`WalkError::Escape`] instead of handing the caller an object to act outside with.
    /// With `create`, a missing component is made in place first; what the walk itself
    /// created is inside the descriptor it came from, so it needs no verification.
    #[cfg(target_os = "linux")]
    pub fn open_dir_fd(&self, parts: &[String], create: bool) -> Result<DirFd, WalkError> {
        let dir_flags = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC;
        let mut fd = open(&self.base, dir_flags, Mode::empty())?;
        for part in parts {
            if matches!(part.as_str(), "" | "." | "..") || part.contains('/') {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("not a name component: {part:?}"),
                )
                .into());
            }
            let opened = match openat(fd.as_fd(), part.as_str(), dir_flags, Mode::empty()) {
                Ok(opened) => opened,
                Err(nix::errno::Errno::ENOENT) if create => {
                    match mkdirat(fd.as_fd(), part.as_str(), Mode::from_bits_truncate(0o777)) {
                        Ok(()) | Err(nix::errno::Errno::EEXIST) => {}
                        Err(e) => return Err(e.into()),
                    }
                    openat(fd.as_fd(), part.as_str(), dir_flags, Mode::empty())?
                }
                Err(e) => return Err(e.into()),
            };
            let resolved = fd_path(&opened).unwrap_or_default();
            if !self.within(&resolved) {
                return Err(WalkError::Escape(part.clone()));
            }
            fd = opened;
        }
        Ok(fd)
    }

    /// Walk every component relative to the directory handle before it. A missing one is
    /// created under that same handle where `create` asks, and each resulting object's own
    /// final name is checked before the next open or the route receives it.
    #[cfg(target_os = "windows")]
    pub fn open_dir_fd(&self, parts: &[String], create: bool) -> Result<DirFd, WalkError> {
        let mut dir = super::windows::open_root(&self.base)?;
        if !self.within(&super::windows::final_path(&dir)?) {
            return Err(WalkError::Escape(String::new()));
        }
        for part in parts {
            if matches!(part.as_str(), "" | "." | "..") || part.contains('/') || part.contains('\\')
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("not a name component: {part:?}"),
                )
                .into());
            }
            let opened = super::windows::open_directory(&dir, OsStr::new(part), create, true)?;
            let resolved = super::windows::final_path(&opened)?;
            if !self.within(&resolved) {
                return Err(WalkError::Escape(part.clone()));
            }
            dir = opened;
        }
        Ok(dir)
    }

    /// The walk where no native directory backend exists (module docs), resolved by canonical
    /// path components. A backslash is a separator on the OSes this serves.
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    pub fn open_dir_fd(&self, parts: &[String], create: bool) -> Result<DirFd, WalkError> {
        let mut dir = self.base.clone();
        for part in parts {
            if matches!(part.as_str(), "" | "." | "..") || part.contains('/') || part.contains('\\')
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("not a name component: {part:?}"),
                )
                .into());
            }
            dir.push(part);
            if create && !dir.is_dir() {
                match std::fs::create_dir(&dir) {
                    Ok(()) => {}
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(e) => return Err(e.into()),
                }
            }
            let resolved = realpath(&dir);
            if !self.within(&resolved) {
                return Err(WalkError::Escape(part.clone()));
            }
            dir = resolved;
        }
        Ok(dir)
    }

    /// Open the directory `parts` names under the root as a descriptor, with the canonical
    /// path it opened to, or `None` when that sits outside the root.
    ///
    /// The walk to the leaf verifies every intermediate component from the descriptor it
    /// opened ([`FileRoot::open_dir_fd`]); the leaf itself is opened following symlinks and
    /// verified the same way, so an in-tree link to another directory in the tree stays
    /// listable the way the resolved string path allowed it while one resolving outside is
    /// refused. `O_DIRECTORY` refuses a file or a FIFO before anything is read, so a FIFO
    /// cannot hold the open waiting for a writer; the error is `NotADirectory`.
    #[cfg(target_os = "linux")]
    pub fn open_resolved_fd(&self, parts: &[String]) -> io::Result<Option<(DirFd, PathBuf)>> {
        let (leaf, dirs) = match parts.split_last() {
            Some(split) => split,
            None => (&String::new(), parts),
        };
        let fd = match self.open_dir_fd(dirs, false) {
            Ok(fd) => fd,
            Err(WalkError::Escape(_)) => return Ok(None),
            Err(WalkError::Io(e)) => return Err(e),
        };
        let fd = if leaf.is_empty() {
            fd
        } else {
            let flags = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC;
            openat(fd.as_fd(), leaf.as_str(), flags, Mode::empty())?
        };
        let Ok(resolved) = fd_path(&fd) else {
            return Ok(None);
        };
        if !self.within(&resolved) {
            return Ok(None);
        }
        Ok(Some((fd, resolved)))
    }

    /// Open one directory through its parent handle and verify its final object. `None` is an
    /// escape; the directory-only native open refuses a leaf of another type.
    #[cfg(target_os = "windows")]
    pub fn open_resolved_fd(&self, parts: &[String]) -> io::Result<Option<(DirFd, PathBuf)>> {
        let (leaf, dirs) = match parts.split_last() {
            Some(split) => split,
            None => (&String::new(), parts),
        };
        let parent = match self.open_dir_fd(dirs, false) {
            Ok(dir) => dir,
            Err(WalkError::Escape(_)) => return Ok(None),
            Err(WalkError::Io(e)) => return Err(e),
        };
        let dir = if leaf.is_empty() {
            parent
        } else {
            super::windows::open_directory(&parent, OsStr::new(leaf), false, true)?
        };
        let resolved = super::windows::final_path(&dir)?;
        if !self.within(&resolved) {
            return Ok(None);
        }
        Ok(Some((dir, resolved)))
    }

    /// The resolved directory where no native handle backend exists (module docs).
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    pub fn open_resolved_fd(&self, parts: &[String]) -> io::Result<Option<(DirFd, PathBuf)>> {
        let (leaf, dirs) = match parts.split_last() {
            Some(split) => split,
            None => (&String::new(), parts),
        };
        let mut dir = match self.open_dir_fd(dirs, false) {
            Ok(dir) => dir,
            Err(WalkError::Escape(_)) => return Ok(None),
            Err(WalkError::Io(e)) => return Err(e),
        };
        if !leaf.is_empty() {
            dir.push(leaf);
        }
        let resolved = realpath(&dir);
        if !self.within(&resolved) {
            return Ok(None);
        }
        if !std::fs::metadata(&resolved)
            .map(|m| m.is_dir())
            .unwrap_or(false)
        {
            return Err(io::Error::new(
                io::ErrorKind::NotADirectory,
                "not a directory",
            ));
        }
        Ok(Some((resolved.clone(), resolved)))
    }

    /// Measure a named child through an already-scoped directory handle, or return `None` when
    /// its target resolves elsewhere. In-tree links can report their verified target without
    /// revealing the kind, size, or timestamps of an object outside the root.
    #[cfg(target_os = "windows")]
    pub fn child_metadata(
        &self,
        parent: &DirFd,
        name: &OsStr,
    ) -> io::Result<Option<std::fs::Metadata>> {
        let object = super::windows::open_read_file(parent, name, true)?;
        if !self.within(&super::windows::final_path(&object)?) {
            return Ok(None);
        }
        Ok(Some(object.metadata()?))
    }

    /// The directory `target` sits in, held by a descriptor walked down from the root one
    /// component at a time, no component followed through a link. `target` is canonical, so a
    /// link met on the walk was swapped in since the check and ends it. The descriptor's own
    /// location is verified before it is returned.
    pub fn pin_parent(&self, target: &Confined) -> Result<DirFd, WalkError> {
        match target.as_path().parent() {
            Some(dir) if self.within(dir) => self.pin_dir(dir),
            _ => Err(WalkError::Escape(target.as_path().display().to_string())),
        }
    }

    /// The directory `dir`, at or under the root, by the Linux no-follow walk.
    #[cfg(target_os = "linux")]
    fn pin_dir(&self, dir: &Path) -> Result<DirFd, WalkError> {
        let escape = || WalkError::Escape(dir.display().to_string());
        let rel = dir.strip_prefix(&self.base).map_err(|_| escape())?;
        let mut fd = open(
            &self.base,
            OFlag::O_PATH | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
            Mode::empty(),
        )?;
        let step = OFlag::O_PATH | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
        for component in rel.components() {
            let Component::Normal(name) = component else {
                return Err(escape());
            };
            fd = openat(fd.as_fd(), name, step, Mode::empty())?;
        }
        if !self.within(&fd_path(&fd).unwrap_or_default()) {
            return Err(escape());
        }
        Ok(fd)
    }

    /// The directory `dir`, held by a native Windows handle. A reparse component opened without
    /// following it is refused: the canonical target contained none when the check resolved it.
    #[cfg(target_os = "windows")]
    fn pin_dir(&self, dir: &Path) -> Result<DirFd, WalkError> {
        let escape = || WalkError::Escape(dir.display().to_string());
        let rel = dir.strip_prefix(&self.base).map_err(|_| escape())?;
        let mut fd = super::windows::open_root(&self.base)?;
        if !self.within(&super::windows::final_path(&fd)?) {
            return Err(escape());
        }
        for component in rel.components() {
            let Component::Normal(name) = component else {
                return Err(escape());
            };
            fd = super::windows::open_directory(&fd, name, false, false)?;
            if super::windows::is_reparse(&fd)? {
                return Err(WalkError::Io(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "a pinned directory component became a reparse point",
                )));
            }
            if !self.within(&super::windows::final_path(&fd)?) {
                return Err(escape());
            }
        }
        Ok(fd)
    }

    /// The directory `dir` by canonical path where no native descriptor backend exists.
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    fn pin_dir(&self, dir: &Path) -> Result<DirFd, WalkError> {
        let escape = || WalkError::Escape(dir.display().to_string());
        let rel = dir.strip_prefix(&self.base).map_err(|_| escape())?;
        let mut fd = self.base.clone();
        for component in rel.components() {
            let Component::Normal(name) = component else {
                return Err(escape());
            };
            fd.push(name);
            if std::fs::symlink_metadata(&fd)?.file_type().is_symlink() {
                return Err(WalkError::Io(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "a pinned directory component became a link",
                )));
            }
        }
        if !self.within(&realpath(&fd)) {
            return Err(escape());
        }
        Ok(fd)
    }

    /// The entry `target` names, held as a [`Pinned`]: its directory by
    /// [`FileRoot::pin_parent`], then the entry relative to that descriptor, `O_PATH` and
    /// `O_NOFOLLOW`, verified from its own descriptor like the walk.
    ///
    /// `target` is canonical, so its own name was no link either, unless one left dangling,
    /// which the path's open fails on too: a link there is refused (`ELOOP`), never followed.
    /// `O_PATH` reads nothing, so a FIFO is held without waiting for a writer and a file that
    /// cannot be read is held without reading it, and each is answered as its path was.
    #[cfg(target_os = "linux")]
    pub fn pin(&self, target: &Confined) -> Result<Pinned, WalkError> {
        let (fd, dir) = match target.as_path().file_name() {
            Some(leaf) if target.as_path() != self.base => {
                let dir = self.pin_parent(target)?;
                let flags = OFlag::O_PATH | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
                let fd = openat(dir.as_fd(), leaf, flags, Mode::empty())?;
                if !self.within(&fd_path(&fd).unwrap_or_default()) {
                    return Err(WalkError::Escape(target.as_path().display().to_string()));
                }
                (fd, Some(dir))
            }
            _ => (self.pin_dir(&self.base)?, None),
        };
        let stat = fstat(&fd)?;
        let kind = SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT;
        if kind == SFlag::S_IFLNK {
            return Err(WalkError::Io(Errno::ELOOP.into()));
        }
        Ok(Pinned {
            path: target.clone(),
            fd,
            dir,
            kind,
            size: u64::try_from(stat.st_size).unwrap_or(0),
        })
    }

    /// The entry `target` names held by a native Windows handle. Neither its parent walk nor its
    /// leaf follows a reparse point; final-path queries only verify the objects already opened.
    /// Kind and size come from that handle's own metadata.
    #[cfg(target_os = "windows")]
    pub fn pin(&self, target: &Confined) -> Result<Pinned, WalkError> {
        let (fd, dir) = match target.as_path().file_name() {
            Some(leaf) if target.as_path() != self.base => {
                let dir = self.pin_parent(target)?;
                let fd = super::windows::open_read_file(&dir, leaf, false)?;
                if super::windows::is_reparse(&fd)? {
                    return Err(WalkError::Io(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "a pinned entry became a reparse point",
                    )));
                }
                if !self.within(&super::windows::final_path(&fd)?) {
                    return Err(WalkError::Escape(target.as_path().display().to_string()));
                }
                (fd, Some(dir))
            }
            _ => (self.pin_dir(&self.base)?, None),
        };
        let meta = fd.metadata()?;
        let size = meta.len();
        Ok(Pinned {
            path: target.clone(),
            fd,
            dir,
            meta,
            size,
        })
    }

    /// The resolved object where no native descriptor backend exists.
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    pub fn pin(&self, target: &Confined) -> Result<Pinned, WalkError> {
        let (fd, dir) = match target.as_path().file_name() {
            Some(_) if target.as_path() != self.base => {
                let dir = self.pin_parent(target)?;
                (target.as_path().to_path_buf(), Some(dir))
            }
            _ => (self.pin_dir(&self.base)?, None),
        };
        let meta = std::fs::symlink_metadata(&fd)?;
        if meta.file_type().is_symlink() {
            return Err(WalkError::Io(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "a pinned entry became a link",
            )));
        }
        let size = meta.len();
        Ok(Pinned {
            path: target.clone(),
            fd,
            dir,
            meta,
            size,
        })
    }

    /// Whether `target` is the root itself rather than an entry within it.
    ///
    /// An empty request path, and the `.` and `a/..` spellings that normalize to one, all
    /// resolve to the root, so a route that acts rather than lists refuses it: a directory is
    /// only ever created inside another, and creating the one the manager is rooted at is not
    /// an operation a client can mean. Browse may still name the root.
    pub fn at_file_root(&self, target: &Path) -> bool {
        let normalize = |p: &Path| -> PathBuf {
            let abs = std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf());
            let mut out = PathBuf::new();
            for c in abs.components() {
                match c {
                    Component::CurDir => {}
                    Component::ParentDir => {
                        out.pop();
                    }
                    other => out.push(other.as_os_str()),
                }
            }
            out
        };
        normalize(target) == normalize(&self.base)
    }
}

/// The status a file listing shows for the entry at `path`, and whether it is a directory.
///
/// A symbolic link is followed where it resolves at or under the root; one that leads out of
/// it is shown as the link itself, so no listing reports the kind, size, or date of a file
/// outside the root, which no route would serve either.
pub fn listing_status(path: &Path, root: &FileRoot) -> io::Result<(Metadata, bool)> {
    let lstat = std::fs::symlink_metadata(path)?;
    if lstat.file_type().is_symlink() && !root.within(&realpath(path)) {
        return Ok((lstat, false));
    }
    let stat = std::fs::metadata(path)?;
    let is_dir = stat.is_dir();
    Ok((stat, is_dir))
}

/// A listing entry's kind, size, and timestamp. Ordinary entries use their handle-reported
/// values; only a reparse entry needs a scoped target lookup, with an outside target shown as
/// the link itself. A target which cannot be opened is omitted as it is through [`listing_status`].
#[cfg(target_os = "windows")]
fn listing_entry_status(
    root: &FileRoot,
    dir: &DirFd,
    entry: &super::windows::DirectoryEntry,
) -> Option<(bool, u64, (i64, i64))> {
    if !entry.reparse {
        return Some((entry.directory, entry.size, entry.mtime));
    }
    match root.child_metadata(dir, &entry.name) {
        Ok(Some(metadata)) => Some((metadata.is_dir(), metadata.len(), mtime_pair(&metadata))),
        Ok(None) => Some((false, entry.size, entry.mtime)),
        Err(_) => None,
    }
}

/// One row of the HTML file index.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexItem {
    /// The entry's name as the filesystem spells it, `/` appended for a directory.
    pub name: Vec<u8>,
    /// `"12.3 KB"` for a file, `-` for a directory.
    pub size: String,
    /// `%Y-%m-%d %H:%M:%S` in local time, `-` for the parent row.
    pub mtime: String,
    pub is_dir: bool,
}

/// One directory's entries as the file index renders them, directories first then by
/// lowercase name, with the parent row first where `include_parent`. The directory is read
/// through the descriptor that pinned it, never by its request name.
pub fn scan_directory(
    dir: &Pinned,
    include_parent: bool,
    root: &FileRoot,
) -> io::Result<Vec<IndexItem>> {
    let mut items = Vec::new();
    if include_parent {
        items.push(IndexItem {
            name: b"../".to_vec(),
            size: "-".into(),
            mtime: "-".into(),
            is_dir: true,
        });
    }

    #[cfg(target_os = "windows")]
    {
        let mut entries = Vec::new();
        for entry in super::windows::read_directory(&dir.fd) {
            let entry = entry?;
            let Some((is_dir, size, (secs, nsec))) = listing_entry_status(root, &dir.fd, &entry)
            else {
                continue;
            };
            let mut name = entry.name.as_encoded_bytes().to_vec();
            if is_dir {
                name.push(b'/');
            }
            entries.push(IndexItem {
                name,
                size: if is_dir {
                    "-".into()
                } else {
                    format!("{:.1} KB", size as f64 / 1024.0)
                },
                mtime: local_time(secs, nsec)
                    .strftime("%Y-%m-%d %H:%M:%S")
                    .to_string(),
                is_dir,
            });
        }
        entries.sort_by(|a, b| {
            (!a.is_dir, a.name.to_ascii_lowercase()).cmp(&(!b.is_dir, b.name.to_ascii_lowercase()))
        });
        items.extend(entries);
        Ok(items)
    }

    #[cfg(not(target_os = "windows"))]
    {
        let mut entries = Vec::new();
        for entry in std::fs::read_dir(dir.proc_path())? {
            let entry = match entry {
                Ok(e) => e,
                Err(e) => {
                    log::warn!(target: "server", "Skipping unreadable directory entry: {e}");
                    continue;
                }
            };
            let (stat, is_dir) = match listing_status(&entry.path(), root) {
                Ok(status) => status,
                Err(e) => {
                    log::warn!(target: "server", "Skipping unreadable directory entry {:?}: {e}", entry.file_name());
                    continue;
                }
            };
            let mut name = entry.file_name().as_encoded_bytes().to_vec();
            if is_dir {
                name.push(b'/');
            }
            let (secs, nsec) = mtime_pair(&stat);
            entries.push(IndexItem {
                name,
                size: if is_dir {
                    "-".into()
                } else {
                    format!("{:.1} KB", stat.len() as f64 / 1024.0)
                },
                mtime: local_time(secs, nsec)
                    .strftime("%Y-%m-%d %H:%M:%S")
                    .to_string(),
                is_dir,
            });
        }
        entries.sort_by(|a, b| {
            (!a.is_dir, a.name.to_ascii_lowercase()).cmp(&(!b.is_dir, b.name.to_ascii_lowercase()))
        });
        items.extend(entries);
        Ok(items)
    }
}

/// A file time in the host's local zone.
pub fn local_time(secs: i64, nsec: i64) -> jiff::ZonedDateTime {
    let nsec = i32::try_from(nsec.clamp(0, 999_999_999)).unwrap_or(0);
    jiff::Timestamp::new(secs, nsec)
        .unwrap_or(jiff::Timestamp::UNIX_EPOCH)
        .to_zoned_datetime(jiff::tz::TimeZone::system())
}

/// One entry of the JSON listing.
#[derive(Clone, Debug, serde::Serialize)]
pub struct BrowseEntry {
    pub name: String,
    /// The root-relative path in normalized spelling.
    pub path: String,
    pub is_dir: bool,
    /// `None` for a directory.
    pub size: Option<u64>,
    /// Local time in ISO 8601 without a zone, microseconds only where they are not zero.
    pub mtime: String,
}

/// Why a JSON listing was refused.
#[derive(Debug)]
pub enum BrowseError {
    /// The entry is missing or is not a directory.
    NotADirectory,
    PermissionDenied,
    /// The folder holds more than [`FILE_LISTING_MAX_ENTRIES`].
    TooLarge,
    Other(io::Error),
}

impl From<io::Error> for BrowseError {
    fn from(e: io::Error) -> Self {
        match e.kind() {
            io::ErrorKind::NotFound | io::ErrorKind::NotADirectory => BrowseError::NotADirectory,
            io::ErrorKind::PermissionDenied => BrowseError::PermissionDenied,
            _ => BrowseError::Other(e),
        }
    }
}

/// Open the directory `parts` names and stat it into JSON entries, sorted directories first
/// then by lowercase name; `rel` is the normalized root-relative spelling for the `path`
/// fields. `None` when the entry resolved outside the root at open time, the race-only
/// spelling of the refusal [`FileRoot::resolve_file_path`] gives statically. The listing reads
/// the pinned directory through its `/proc/self/fd` path on Linux or its native directory
/// handle on Windows, never a name that could have been swapped since the path was validated.
pub fn browse_dir(
    root: &FileRoot,
    parts: &[String],
    rel: &str,
    max_entries: usize,
) -> Result<Option<Vec<BrowseEntry>>, BrowseError> {
    let Some((dir_fd, _)) = root.open_resolved_fd(parts)? else {
        return Ok(None);
    };
    let mut entries = Vec::new();
    // Where the pinned directory is listed from: the kernel's record of the descriptor on
    // Linux, the resolved path on a platform without a native backend (module docs).
    #[cfg(target_os = "windows")]
    for entry in super::windows::read_directory(&dir_fd) {
        let entry = entry?;
        if entries.len() >= max_entries {
            return Err(BrowseError::TooLarge);
        }
        let Some((is_dir, size, (secs, nsec))) = listing_entry_status(root, &dir_fd, &entry) else {
            continue;
        };
        let name = entry.name.to_string_lossy().into_owned();
        let path = if rel.is_empty() {
            name.clone()
        } else {
            format!("{rel}/{name}")
        };
        entries.push(BrowseEntry {
            size: (!is_dir).then_some(size),
            mtime: isoformat(secs, nsec),
            name,
            path,
            is_dir,
        });
    }
    #[cfg(not(target_os = "windows"))]
    let listing = {
        #[cfg(target_os = "linux")]
        let dir = PathBuf::from(format!("/proc/self/fd/{}", dir_fd.as_raw_fd()));
        #[cfg(not(target_os = "linux"))]
        let dir = dir_fd.clone();
        std::fs::read_dir(dir)?
    };
    #[cfg(not(target_os = "windows"))]
    for entry in listing {
        let Ok(entry) = entry else { continue };
        if entries.len() >= max_entries {
            return Err(BrowseError::TooLarge);
        }
        let Ok((stat, is_dir)) = listing_status(&entry.path(), root) else {
            continue;
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = if rel.is_empty() {
            name.clone()
        } else {
            format!("{rel}/{name}")
        };
        let (secs, nsec) = mtime_pair(&stat);
        entries.push(BrowseEntry {
            size: if is_dir { None } else { Some(stat.len()) },
            mtime: isoformat(secs, nsec),
            name,
            path,
            is_dir,
        });
    }
    entries.sort_by(|a, b| {
        (!a.is_dir, a.name.to_lowercase()).cmp(&(!b.is_dir, b.name.to_lowercase()))
    });
    Ok(Some(entries))
}

/// A file time in ISO 8601 without a zone: local time, the microseconds present only where they are
/// not zero.
fn isoformat(secs: i64, nsec: i64) -> String {
    let t = local_time(secs, nsec);
    let micros = nsec.clamp(0, 999_999_999) / 1000;
    if micros == 0 {
        t.strftime("%Y-%m-%dT%H:%M:%S").to_string()
    } else {
        format!("{}.{micros:06}", t.strftime("%Y-%m-%dT%H:%M:%S"))
    }
}

#[cfg(test)]
pub(crate) mod seam {
    //! The instant between the confinement's check and the act that follows it, where a
    //! concurrent writer would swap a name: a test arms an action on a resolved path, and the
    //! next check that resolves to that path runs it once before returning.

    use std::path::{Path, PathBuf};
    use std::sync::Mutex;

    type Action = Box<dyn FnOnce() + Send>;

    static ARMED: Mutex<Vec<(PathBuf, Action)>> = Mutex::new(Vec::new());

    /// Run `action` right after the next check that resolves to `resolved`.
    #[cfg(target_os = "linux")]
    pub(crate) fn arm(resolved: &Path, action: impl FnOnce() + Send + 'static) {
        ARMED
            .lock()
            .unwrap()
            .push((resolved.to_path_buf(), Box::new(action)));
    }

    /// The check resolved `resolved`: run the action armed on it.
    pub(super) fn after_check(resolved: &Path) {
        let action = {
            let mut armed = ARMED.lock().unwrap();
            armed
                .iter()
                .position(|(path, _)| path == resolved)
                .map(|at| armed.remove(at).1)
        };
        if let Some(action) = action {
            action();
        }
    }
}

#[cfg(test)]
mod tests {
    //! The confinement primitives and the descriptor walk.

    use super::*;
    #[cfg(target_os = "linux")]
    use std::os::unix::fs::symlink;
    #[cfg(target_os = "linux")]
    use std::time::Duration;

    #[cfg(target_os = "linux")]
    fn scratch(prefix: &str) -> PathBuf {
        let dir = tempfile::Builder::new()
            .prefix(&format!("{prefix}-"))
            .tempdir()
            .unwrap()
            .keep();
        std::fs::canonicalize(dir).unwrap()
    }

    fn parts(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[cfg(target_os = "linux")]
    fn raises_escape(root: &FileRoot, p: &[&str]) -> bool {
        matches!(
            root.open_dir_fd(&parts(p), false),
            Err(WalkError::Escape(_))
        )
    }

    /// Off Linux, `within` compares a verbatim final path against the configured root by
    /// normalized spelling: a child is inside, a sibling extending the root's name is
    /// not, and drive-letter case does not change either answer.
    #[cfg(target_os = "windows")]
    #[test]
    fn within_matches_final_paths_against_the_configured_root() {
        let root = FileRoot::new(PathBuf::from(r"C:\selkies\files"));
        assert!(root.within(Path::new(r"\\?\C:\selkies\files")));
        assert!(root.within(Path::new(r"\\?\C:\selkies\files\sub\doc.pdf")));
        assert!(
            root.within(Path::new(r"c:\SELKIES\FILES\sub\doc.pdf")),
            "case does not change containment"
        );
        assert!(
            !root.within(Path::new(r"\\?\C:\selkies\files-extra\doc.pdf")),
            "a sibling extending the root's name is outside"
        );
        assert!(!root.within(Path::new(r"\\?\D:\selkies\files\doc.pdf")));
    }

    #[test]
    fn file_parts_normalizes_and_refuses_escapes() {
        assert_eq!(file_parts("../x"), None, "traversal is the escape");
        assert_eq!(
            file_parts("a/../../x"),
            None,
            "a buried round trip that still escapes"
        );
        assert_eq!(
            file_parts("./a/./b"),
            Some(parts(&["a", "b"])),
            "dot components drop out"
        );
        assert_eq!(file_parts("a/.."), Some(vec![]), "nothing left is the root");
        assert_eq!(
            file_parts("a\x00b"),
            None,
            "a NUL byte is refused rather than raised on"
        );
        assert_eq!(file_parts(""), Some(vec![]));
        assert_eq!(file_parts(".//real/"), Some(parts(&["real"])));
        #[cfg(not(target_os = "linux"))]
        assert_eq!(
            file_parts("a\\..\\b"),
            Some(parts(&["b"])),
            "off Linux the backslash separates and normalizes like the slash"
        );
    }

    /// The resolve and walk cases read the Unix tree the confinement was built around:
    /// symlinks, a FIFO, and the kernel's record of a descriptor.
    #[cfg(target_os = "linux")]
    #[test]
    fn resolve_confines_to_the_root() {
        let base = scratch("selkies-confinement");
        let root = FileRoot::new(base.clone());
        std::fs::create_dir_all(base.join("sub dir")).unwrap();
        std::fs::write(base.join("sub dir/plain.bin"), b"0123456789").unwrap();
        assert_eq!(root.resolve_file_path("a\x00b"), None);
        assert_eq!(
            root.resolve_file_path(""),
            Some(Confined(base.clone())),
            "an empty path is the root itself"
        );
        assert_eq!(
            root.resolve_file_path("sub dir/plain.bin"),
            Some(Confined(base.join("sub dir/plain.bin")))
        );
        symlink("sub dir/plain.bin", base.join("in-link")).unwrap();
        assert_eq!(
            root.resolve_file_path("in-link"),
            Some(Confined(base.join("sub dir/plain.bin"))),
            "an in-tree link resolves to what it names"
        );
        assert_eq!(
            root.resolve_file_path("gone/../../x"),
            None,
            "a traversal past a directory that does not exist yet"
        );
        assert_eq!(
            root.resolve_name("in-link"),
            Some(Confined(base.join("sub dir/plain.bin")))
        );
        for name in [
            "",
            ".",
            "..",
            "sub dir/plain.bin",
            "/in-link",
            "in-link\\",
            "a\x00b",
        ] {
            assert_eq!(root.resolve_name(name), None, "not one name: {name:?}");
        }

        let sibling = base
            .parent()
            .unwrap()
            .join(format!("{}x", base.file_name().unwrap().to_str().unwrap()));
        std::fs::create_dir_all(&sibling).unwrap();
        std::fs::write(sibling.join("secret.txt"), "outside").unwrap();
        let sibling_rel = Path::new("..").join(sibling.file_name().unwrap());
        symlink(&sibling_rel, base.join("alias-dir")).unwrap();
        symlink(sibling_rel.join("secret.txt"), base.join("alias-file")).unwrap();
        assert_eq!(
            root.resolve_file_path("alias-dir/secret.txt"),
            None,
            "a sibling extending the root's name"
        );
        assert_eq!(root.resolve_file_path("alias-dir"), None);
        assert_eq!(
            root.resolve_file_path("alias-file"),
            None,
            "a leaf link to that sibling is refused"
        );
        assert!(
            raises_escape(&root, &["alias-dir"]),
            "the walk refuses the sibling link like the check"
        );
        std::fs::remove_dir_all(&sibling).unwrap();
        std::fs::remove_dir_all(&base).unwrap();

        let slash = FileRoot::new(PathBuf::from("/"));
        assert_eq!(
            slash.resolve_file_path("tmp"),
            Some(Confined(PathBuf::from("/tmp"))),
            "a root of /"
        );
        let fd = slash.open_dir_fd(&parts(&["tmp"]), false).unwrap();
        assert_eq!(fd_path(&fd).unwrap(), PathBuf::from("/tmp"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_descriptor_walk_verifies_each_open() {
        let base = scratch("selkies-walk");
        let root = FileRoot::new(base.clone());
        std::fs::create_dir_all(base.join("real")).unwrap();
        std::fs::write(base.join("real/plain.txt"), b"payload").unwrap();
        symlink("real", base.join("docs")).unwrap();
        symlink(base.parent().unwrap(), base.join("away")).unwrap();

        let fd = root.open_dir_fd(&[], false).unwrap();
        assert!(fd_path(&fd).unwrap().is_dir(), "an empty walk is the root");
        assert!(matches!(
            root.open_dir_fd(&parts(&["missing"]), false),
            Err(WalkError::Io(_))
        ));
        let fd = root
            .open_dir_fd(&parts(&["missing", "deep"]), true)
            .unwrap();
        drop(fd);
        assert!(
            base.join("missing/deep").is_dir(),
            "create makes the missing intermediates in place"
        );
        let fd = root.open_dir_fd(&parts(&["docs"]), false).unwrap();
        assert_eq!(
            fd_path(&fd).unwrap().file_name().unwrap(),
            "real",
            "an in-tree link is followed"
        );
        assert!(
            raises_escape(&root, &["away"]),
            "a link out of the tree ends it"
        );

        let opened = root
            .open_resolved_fd(&parts(&["docs"]))
            .unwrap()
            .expect("in-tree leaf link opens");
        assert_eq!(opened.1, std::fs::canonicalize(base.join("real")).unwrap());
        assert!(
            root.open_resolved_fd(&parts(&["away"])).unwrap().is_none(),
            "a leaf link out is refused"
        );
        let opened = root
            .open_resolved_fd(&parts(&["real"]))
            .unwrap()
            .expect("a plain directory opens");
        assert_eq!(opened.1, base.join("real"));
        assert!(
            matches!(root.open_resolved_fd(&parts(&["absent"])), Err(e) if e.kind() == io::ErrorKind::NotFound)
        );
        std::fs::write(base.join("plain.txt"), b"payload").unwrap();
        assert!(
            matches!(root.open_resolved_fd(&parts(&["plain.txt"])), Err(e) if e.kind() == io::ErrorKind::NotADirectory),
            "a file is not a directory"
        );
        nix::unistd::mkfifo(&base.join("pipe"), Mode::from_bits_truncate(0o600)).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let fifo_root = root;
        std::thread::spawn(move || {
            tx.send(matches!(fifo_root.open_resolved_fd(&parts(&["pipe"])), Err(e) if e.kind() == io::ErrorKind::NotADirectory))
                .ok();
        });
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(5)),
            Ok(true),
            "a FIFO is refused at once, not waited on for a writer"
        );
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// What the check resolved is what is pinned: a name swapped for a link since is refused,
    /// at the leaf or above it, and a pinned entry and directory stay the objects they were
    /// when their names move away.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_pin_holds_what_the_check_resolved() {
        let base = scratch("selkies-pin");
        let outside = scratch("selkies-pin-outside");
        std::fs::write(outside.join("secret.txt"), b"outside").unwrap();
        let root = FileRoot::new(base.clone());
        std::fs::create_dir_all(base.join("real")).unwrap();
        std::fs::write(base.join("real/plain.txt"), b"payload").unwrap();
        symlink("real/plain.txt", base.join("in-link")).unwrap();
        let read = |pinned: &Pinned| std::fs::read(pinned.proc_path()).unwrap();

        let pinned = root
            .pin(&root.resolve_file_path("in-link").unwrap())
            .unwrap();
        assert_eq!(
            (pinned.is_file(), pinned.size(), read(&pinned)),
            (true, 7, b"payload".to_vec()),
            "an in-tree link pins its target"
        );
        let top = root.pin(&root.resolve_file_path("").unwrap()).unwrap();
        assert!(
            !top.is_file() && top.as_path() == base,
            "the root pins itself"
        );
        assert_eq!(
            top.remove_file().unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );

        let leaf = root.resolve_file_path("real/plain.txt").unwrap();
        std::fs::rename(base.join("real/plain.txt"), base.join("real/kept.txt")).unwrap();
        symlink(outside.join("secret.txt"), base.join("real/plain.txt")).unwrap();
        assert!(
            matches!(root.pin(&leaf), Err(WalkError::Io(e)) if e.raw_os_error() == Some(libc::ELOOP)),
            "a leaf swapped for a link out is refused"
        );
        std::fs::remove_file(base.join("real/plain.txt")).unwrap();
        std::fs::rename(base.join("real/kept.txt"), base.join("real/plain.txt")).unwrap();

        let pinned = root.pin(&leaf).unwrap();
        let dir = root.pin_parent(&leaf).unwrap();
        std::fs::rename(base.join("real"), base.join("moved")).unwrap();
        symlink(&outside, base.join("real")).unwrap();
        assert!(
            root.pin(&leaf).is_err() && root.pin_parent(&leaf).is_err(),
            "a directory swapped for a link out is refused"
        );
        assert_eq!(read(&pinned), b"payload", "the pinned file is still read");
        openat(
            dir.as_fd(),
            "made.txt",
            OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            Mode::from_bits_truncate(0o600),
        )
        .unwrap();
        assert!(
            base.join("moved/made.txt").exists() && !outside.join("made.txt").exists(),
            "a file made in the pinned directory lands there"
        );
        pinned.remove_file().unwrap();
        assert!(
            !base.join("moved/plain.txt").exists() && outside.join("secret.txt").exists(),
            "and is removed from there"
        );

        assert!(matches!(
            root.pin_parent(&root.resolve_file_path("gone/take.mp4").unwrap()),
            Err(WalkError::Io(e)) if e.kind() == io::ErrorKind::NotFound
        ));
        std::fs::create_dir_all(base.join("search-only")).unwrap();
        std::fs::write(base.join("search-only/inner.txt"), b"inner").unwrap();
        std::fs::set_permissions(
            base.join("search-only"),
            std::os::unix::fs::PermissionsExt::from_mode(0o311),
        )
        .unwrap();
        let inner = root.pin(&root.resolve_file_path("search-only/inner.txt").unwrap());
        std::fs::set_permissions(
            base.join("search-only"),
            std::os::unix::fs::PermissionsExt::from_mode(0o755),
        )
        .unwrap();
        assert_eq!(
            inner.map(|p| read(&p)).unwrap(),
            b"inner",
            "a directory that can be searched but not read is walked"
        );
        std::fs::remove_dir_all(&base).unwrap();
        std::fs::remove_dir_all(&outside).unwrap();
    }
}
