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
//! where it landed from the descriptor itself (the system's own record of the object, which a name
//! swapped after the open cannot change), and the act is named through the held descriptor, so a
//! symlink planted between the check and the act cannot steer it outside the root, the one case the
//! string check cannot see. An in-tree symlink stays what it always was, a link the manager follows
//! the way the resolved path did.
//!
//! The routes that hand a file out (the index's download and listing, a printed document, a catalog
//! icon) and the recording act on the canonical path the check resolved, by descriptor:
//! [`FileRoot::pin`] walks it from the root without following a link, since it holds none, and
//! opens its entry without following one, so what the check answered for is what they serve, list,
//! take, or record into ([`Pinned`], [`FileRoot::pin_parent`]). An in-tree link a request names was
//! followed by the check, so they act on its target.
//!
//! What the routes do in a directory they hold is [`dir`].
//!
//! The rules are written once, here; how a name is opened relative to a directory and how a
//! descriptor tells where it is are each system's (`linux.rs`, `windows.rs`).

#![warn(clippy::undocumented_unsafe_blocks)]

pub mod dir;
#[cfg_attr(target_os = "linux", path = "linux.rs")]
#[cfg_attr(windows, path = "windows.rs")]
mod os;

use std::ffi::OsStr;
use std::fmt;
use std::io;
use std::path::{Component, Path, PathBuf};

pub use os::Handle;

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
/// calls that would see it.
pub fn file_parts(rel: &str) -> Option<Vec<String>> {
    if rel.contains('\0') {
        return None;
    }
    let rel = rel.trim_matches(|c| c == '/' || c == '\\');
    let mut parts: Vec<&str> = Vec::new();
    for component in rel.split(os::SEPARATORS) {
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
/// Pinning reads nothing, so it needs no permission the path's lookup did not. An act opens the
/// held object ([`Pinned::open`], on Linux also [`Pinned::proc_path`]), and the system checks the
/// permissions an open of the path would need.
#[derive(Debug)]
pub struct Pinned {
    path: Confined,
    fd: Handle,
    /// The directory the entry was opened in; `None` for the root itself.
    dir: Option<Handle>,
    file: bool,
    size: u64,
}

impl Pinned {
    /// The canonical path the check resolved: the name the entry is typed and offered by.
    pub fn as_path(&self) -> &Path {
        self.path.as_path()
    }

    /// Whether the entry is a regular file.
    pub fn is_file(&self) -> bool {
        self.file
    }

    /// The entry's size when it was pinned.
    pub fn size(&self) -> u64 {
        self.size
    }

    /// Open the entry for reading, whatever its name leads to now.
    pub fn open(&self) -> io::Result<std::fs::File> {
        os::reopen(&self.fd)
    }

    /// `/proc/self/fd/N` for the held descriptor: a path to this object, whatever its name
    /// leads to now, for the calls that take a path (`File::open`, `read_dir`, `ServeFile`).
    #[cfg(target_os = "linux")]
    pub fn proc_path(&self) -> PathBuf {
        os::proc_path(&self.fd)
    }

    /// The same entry held once more.
    #[cfg(windows)]
    pub fn try_clone(&self) -> io::Result<Self> {
        Ok(Pinned {
            path: self.path.clone(),
            fd: self.fd.try_clone()?,
            dir: self.dir.as_ref().map(Handle::try_clone).transpose()?,
            file: self.file,
            size: self.size,
        })
    }

    /// Remove the entry, a file: on Linux its name in the directory it was opened in, on Windows the
    /// file itself, whatever its name is now.
    pub fn remove_file(&self) -> io::Result<()> {
        let (Some(dir), Some(leaf)) = (&self.dir, self.path.as_path().file_name()) else {
            return Err(io::ErrorKind::InvalidInput.into());
        };
        os::remove(dir, leaf, &self.fd)
    }
}

/// A root directory and the confinement of every path named under it: the file manager, the
/// print spool, the apps catalog's icons.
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
        os::within(&self.base, resolved)
    }

    /// Resolve a root-relative path to its canonical path at or under the root, or `None` when it
    /// escapes or a component is no name the system takes. An empty path resolves to the root
    /// itself, which browse may name and the routes that act refuse.
    ///
    /// The confinement is the canonicalize-then-prefix comparison the static path checker
    /// recognizes: the parent of the leaf is canonicalized, and both it and the canonical leaf
    /// must sit at or under the root. Looking a path up follows its links, which on Windows connects
    /// to another machine where one leads there, so a path with such a link is refused before it is
    /// looked up. The file manager's routes that create, list, and pack act on a descriptor instead:
    /// they open the directory through [`FileRoot::open_dir_fd`] and
    /// [`FileRoot::open_resolved_fd`], whose descriptor holds the object this check validated.
    pub fn resolve_file_path(&self, rel: &str) -> Option<Confined> {
        let parts = file_parts(rel)?;
        if !parts.iter().all(|part| os::is_name(part)) {
            return None;
        }
        let Some((leaf, dirs)) = parts.split_last() else {
            return Some(Confined(self.base.clone()));
        };
        let mut parent = self.base.clone();
        for dir in dirs {
            parent.push(dir);
        }
        os::stays_here(&self.base, &parent.join(leaf)).ok()?;
        let parent = realpath(&parent);
        let resolved = realpath(&parent.join(leaf));
        if !self.within(&parent) || !self.within(&resolved) {
            return None;
        }
        #[cfg(any(test, feature = "seam"))]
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

    /// Open the directory `parts` names under the root as a descriptor, descending one component at
    /// a time, each named relative to the descriptor before it and verified from the descriptor it
    /// opened to rather than by the name it went in under.
    ///
    /// A symlinked component is followed the way the resolved string path followed it, and what
    /// makes that safe where the string was not is the verification: the descriptor says where each
    /// open really landed. A component that resolves outside the root, planted before the walk or
    /// in the instant of it, ends the walk with [`WalkError::Escape`] instead of handing the caller
    /// an object to act outside with. With `create`, a missing component is made in place first;
    /// what the walk itself created is inside the descriptor it came from, so it needs no
    /// verification.
    pub fn open_dir_fd(&self, parts: &[String], create: bool) -> Result<Handle, WalkError> {
        let mut fd = os::open_root(&self.base)?;
        for part in parts {
            if !os::is_name(part) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("not a name component: {part:?}"),
                )
                .into());
            }
            let opened = os::open_dir(&self.base, &fd, part, create)?;
            let resolved = os::landed(&opened).unwrap_or_default();
            if !self.within(&resolved) {
                return Err(WalkError::Escape(part.clone()));
            }
            fd = opened;
        }
        Ok(fd)
    }

    /// Open the directory `parts` names under the root as a descriptor, with the canonical
    /// path it opened to, or `None` when that sits outside the root.
    ///
    /// The walk to the leaf verifies every intermediate component from the descriptor it opened
    /// ([`FileRoot::open_dir_fd`]); the leaf itself is opened following symlinks and verified the
    /// same way, so an in-tree link to another directory in the tree stays listable the way the
    /// resolved string path allowed it while one resolving outside is refused. The open refuses a
    /// file or a FIFO before anything is read, so a FIFO cannot hold the open waiting for a writer;
    /// the error is `NotADirectory`.
    pub fn open_resolved_fd(&self, parts: &[String]) -> io::Result<Option<(Handle, PathBuf)>> {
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
            os::open_dir(&self.base, &fd, leaf, false)?
        };
        let Ok(resolved) = os::landed(&fd) else {
            return Ok(None);
        };
        if !self.within(&resolved) {
            return Ok(None);
        }
        Ok(Some((fd, resolved)))
    }

    /// The directory `target` sits in, held by a descriptor walked down from the root one component
    /// at a time, no component followed through a link.
    ///
    /// `target` is canonical, so no directory on it was a link when the check resolved it: a link
    /// met on the walk was swapped in since and ends it, as a component that is missing or not a
    /// directory ends it the way the path's lookup would have failed. The walk takes no more than
    /// the search permission that lookup takes, so a directory that can be searched but not read is
    /// walked as the path was. Where the walk landed is verified from the descriptor, so a
    /// directory moved out of the root while it ran is [`WalkError::Escape`].
    pub fn pin_parent(&self, target: &Confined) -> Result<Handle, WalkError> {
        match target.as_path().parent() {
            Some(dir) if self.within(dir) => self.pin_dir(dir),
            _ => Err(WalkError::Escape(target.as_path().display().to_string())),
        }
    }

    /// The directory `dir`, at or under the root, by the walk [`FileRoot::pin_parent`] takes.
    fn pin_dir(&self, dir: &Path) -> Result<Handle, WalkError> {
        let escape = || WalkError::Escape(dir.display().to_string());
        let rel = dir.strip_prefix(&self.base).map_err(|_| escape())?;
        let mut fd = os::pin_root(&self.base)?;
        for component in rel.components() {
            let Component::Normal(name) = component else {
                return Err(escape());
            };
            fd = os::pin_dir(&fd, name)?;
        }
        if !self.within(&os::landed(&fd).unwrap_or_default()) {
            return Err(escape());
        }
        Ok(fd)
    }

    /// The entry `target` names, held as a [`Pinned`]: its directory by
    /// [`FileRoot::pin_parent`], then the entry relative to that descriptor, no link followed,
    /// verified from its own descriptor like the walk.
    ///
    /// `target` is canonical, so its own name was no link either, unless one left dangling,
    /// which the path's open fails on too: a link there is refused, never followed.
    pub fn pin(&self, target: &Confined) -> Result<Pinned, WalkError> {
        let (fd, dir) = match target.as_path().file_name() {
            Some(leaf) if target.as_path() != self.base => {
                let dir = self.pin_parent(target)?;
                let fd = os::pin_entry(&dir, leaf)?;
                if !self.within(&os::landed(&fd).unwrap_or_default()) {
                    return Err(WalkError::Escape(target.as_path().display().to_string()));
                }
                (fd, Some(dir))
            }
            _ => (self.pin_dir(&self.base)?, None),
        };
        let (file, size) = os::status(&fd)?;
        Ok(Pinned {
            path: target.clone(),
            fd,
            dir,
            file,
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

#[cfg(any(test, feature = "seam"))]
pub mod seam {
    //! The instant between the confinement's check and the act that follows it, where a
    //! concurrent writer would swap a name: a test arms an action on a resolved path, and the
    //! next check that resolves to that path runs it once before returning.

    use std::path::{Path, PathBuf};
    use std::sync::Mutex;

    type Action = Box<dyn FnOnce() + Send>;

    static ARMED: Mutex<Vec<(PathBuf, Action)>> = Mutex::new(Vec::new());

    /// Run `action` right after the next check that resolves to `resolved`.
    pub fn arm(resolved: &Path, action: impl FnOnce() + Send + 'static) {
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

#[cfg(all(test, target_os = "linux"))]
mod tests {
    //! The confinement primitives and the descriptor walk.

    use super::os::landed;
    use super::*;
    use nix::fcntl::{OFlag, openat};
    use nix::sys::stat::Mode;
    use std::os::fd::AsFd;
    use std::os::unix::fs::symlink;
    use std::time::Duration;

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

    fn raises_escape(root: &FileRoot, p: &[&str]) -> bool {
        matches!(
            root.open_dir_fd(&parts(p), false),
            Err(WalkError::Escape(_))
        )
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
    }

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
        assert_eq!(landed(&fd).unwrap(), PathBuf::from("/tmp"));
    }

    #[test]
    fn the_descriptor_walk_verifies_each_open() {
        let base = scratch("selkies-walk");
        let root = FileRoot::new(base.clone());
        std::fs::create_dir_all(base.join("real")).unwrap();
        std::fs::write(base.join("real/plain.txt"), b"payload").unwrap();
        symlink("real", base.join("docs")).unwrap();
        symlink(base.parent().unwrap(), base.join("away")).unwrap();

        let fd = root.open_dir_fd(&[], false).unwrap();
        assert!(landed(&fd).unwrap().is_dir(), "an empty walk is the root");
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
            landed(&fd).unwrap().file_name().unwrap(),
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

#[cfg(test)]
mod everywhere {
    //! What holds on every system, with no link in it.

    use super::*;
    use std::io::Read;

    #[test]
    fn a_pinned_file_is_read_whole_each_time_and_removed() {
        let scratch = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(scratch.path()).unwrap();
        let root = FileRoot::new(base.clone());
        let made = root.open_dir_fd(&["docs".into(), "deep".into()], true);
        assert_eq!(os::landed(&made.unwrap()).unwrap(), base.join("docs/deep"));
        std::fs::write(base.join("docs/deep/a"), b"payload").unwrap();

        let target = root.resolve_file_path("docs/deep/a").unwrap();
        let pinned = root.pin(&target).unwrap();
        assert!(pinned.is_file() && pinned.size() == 7);
        let (mut first, mut second) = (pinned.open().unwrap(), pinned.open().unwrap());
        let (mut start, mut whole) = ([0; 3], String::new());
        first.read_exact(&mut start).unwrap();
        second.read_to_string(&mut whole).unwrap();
        assert_eq!((&start, whole.as_str()), (b"pay", "payload"));
        drop((first, second));

        pinned.remove_file().unwrap();
        drop(pinned);
        assert!(!base.join("docs/deep/a").exists());
    }

    #[test]
    fn a_pinned_file_is_the_one_checked_after_another_takes_its_name() {
        let scratch = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(scratch.path()).unwrap();
        let root = FileRoot::new(base.clone());
        std::fs::write(base.join("report.txt"), b"payload").unwrap();
        let target = root.resolve_file_path("report.txt").unwrap();
        let pinned = root.pin(&target).unwrap();
        std::fs::rename(base.join("report.txt"), base.join("kept.txt")).unwrap();
        std::fs::write(base.join("report.txt"), b"another").unwrap();
        let read = io::read_to_string(pinned.open().unwrap()).unwrap();
        assert_eq!(read, "payload");
    }

    #[test]
    fn a_directory_is_opened_as_one_and_a_missing_name_is_missing() {
        let scratch = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(scratch.path()).unwrap();
        let root = FileRoot::new(base.clone());
        std::fs::write(base.join("plain.txt"), b"payload").unwrap();
        let kind = |name: &str| root.open_resolved_fd(&[name.into()]).unwrap_err().kind();
        assert_eq!(kind("plain.txt"), io::ErrorKind::NotADirectory);
        assert_eq!(kind("absent"), io::ErrorKind::NotFound);
        for name in ["", ".", "..", "a/b"] {
            assert!(root.open_dir_fd(&[name.into()], true).is_err(), "{name:?}");
        }
        let top = root.pin(&root.resolve_file_path("").unwrap()).unwrap();
        assert!(!top.is_file() && top.as_path() == base);
        assert!(top.remove_file().is_err());
        assert!(root.resolve_file_path("docs/../../x").is_none());
    }

    #[test]
    fn a_held_directory_makes_lists_replaces_and_removes_its_entries() {
        use dir::Kind;
        use std::io::Write;
        let scratch = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(scratch.path()).unwrap();
        let root = FileRoot::new(base.clone());
        let held = root.open_dir_fd(&[], false).unwrap();

        dir::make_directory(&held, "sub").unwrap();
        let taken = |done: io::Result<()>| done.unwrap_err().kind() == io::ErrorKind::AlreadyExists;
        assert!(taken(dir::make_directory(&held, "sub")));
        dir::create_file(&held, "a")
            .unwrap()
            .write_all(b"one")
            .unwrap();
        assert!(taken(dir::create_file(&held, "a").map(drop)));
        dir::append_file(&held, "a")
            .unwrap()
            .write_all(b"two")
            .unwrap();
        assert_eq!(dir::size(&held, "a").unwrap(), 6);

        std::fs::write(base.join("b"), b"older").unwrap();
        dir::replace_file(&held, "a", "b").unwrap();
        let (file, status) = dir::open_file(&held, OsStr::new("b")).unwrap();
        assert_eq!(io::read_to_string(file).unwrap(), "onetwo");
        assert_eq!((status.kind, status.size), (Kind::File, 6));
        assert!(dir::open_file(&held, OsStr::new("sub")).is_err());

        let sorted = |mut names: Vec<_>| {
            names.sort();
            names
        };
        let own = dir::entries(&held)
            .unwrap()
            .map(|(name, s)| (name, s.kind == Kind::Directory));
        let all = sorted(vec![("b".into(), false), ("sub".into(), true)]);
        assert_eq!(sorted(own.collect()), all);
        let pinned = root.pin(&root.resolve_file_path("").unwrap()).unwrap();
        let shown = root.pinned_listing(&pinned).unwrap();
        let shown = shown.map(Result::unwrap);
        let shown = shown.map(|(name, s)| (name, s.unwrap().kind == Kind::Directory));
        assert_eq!(sorted(shown.collect()), all);
        let sub = dir::open_directory(&held, OsStr::new("sub")).unwrap();
        assert_eq!(dir::entries(&sub).unwrap().count(), 0);

        dir::remove_file(&held, "b").unwrap();
        assert!(!base.join("b").exists() && dir::size(&held, "b").is_err());
    }
}
