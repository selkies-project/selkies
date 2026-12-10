/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The release bundle a single-file executable carries, which it unpacks and becomes.
//!
//! The executable is the bundle's server but for its run path, then the whole bundle
//! ([`super::payload`]). It unpacks the bundle, its own server with its run path back included,
//! and executes that server in its place ([`become_unpacked`]), so what runs is the bundle
//! itself: it finds its libraries, programs, and data where it stands. The executable has no
//! run path, as the bundle's would name a directory beside wherever the file is, which may be
//! another user's to write to, and even the C library is looked for there, before any code here
//! runs.
//!
//! The bundle goes to `selkies/bundle/<digest>` in the user's state home. The digest is the
//! archive's, so every start of one release finds the same tree, and another release's is left
//! to the sessions that still run from it. A quarantined session's own XDG homes are elsewhere,
//! and [`QUARANTINE_VAR`] names a directory in the user's, so an executable started in one
//! finds the same tree too. Where programs cannot run from there, or there is no home, a
//! directory of the user's own in the temporary directory takes its place.
//!
//! A tree is written beside its place and renamed into it whole, so one that is there is
//! complete, and of two starts that write it at once the second takes the first's. Since
//! programs and libraries are loaded from it, only a directory that the user owns and no one
//! else can write to is used.

use std::fs::{DirBuilder, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, FileExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use aws_lc_rs::digest;
use nix::sys::statvfs::{FsFlags, statvfs};
use zip::ZipArchive;

use super::payload::{FOOTER_LEN, Footer, SERVER, Server};
use crate::quarantine::{self, QUARANTINE_VAR};

/// The running executable, which this opens even where its file has been replaced.
const SELF: &str = "/proc/self/exe";

/// Become the server of the bundle the running executable carries, unpacking it where it is
/// not there yet, with the same arguments, environment, and process ID. Returns where the
/// executable carries none, as the unpacked server does not, and where none can be unpacked or
/// run, which this reports: the server then finds what it needs on the host alone.
pub fn become_unpacked() {
    let Ok(Some(archive)) = Archive::open(Path::new(SELF)) else {
        return;
    };
    let why = match archive.unpacked(&stores(|name| std::env::var(name).ok())) {
        Ok(root) => {
            let failed = exec_server(&root);
            format!("{}: {failed}", root.join(SERVER).display())
        }
        Err(why) => why,
    };
    eprintln!(
        "selkies: cannot run the bundle this executable carries ({why}). It goes on with the \
         host's programs and libraries alone, which the Wayland backend and sound then need; \
         XDG_STATE_HOME names another place to unpack it to"
    );
}

/// Execute the server of the tree at `root` in place of this one, with the same arguments and
/// environment. The tree is opened once, as a directory, and each step down to the server, the
/// tree, `bin`, and the server itself, is opened from the one before without following a link and
/// checked to be the user's own and no one else's to write to, on the descriptor; the server is
/// then executed by that descriptor (`fexecve`), so what runs is the file that was checked, whatever
/// a name on the way is changed to meanwhile. Both C libraries' loaders find `$ORIGIN` from
/// `/proc/self/exe`, so the bundle's libraries are found as before. The signal mask and `SIGPIPE`
/// are reset as `Command` resets them. Returns only on failure.
fn exec_server(root: &Path) -> io::Error {
    use nix::fcntl::{OFlag, open, openat};
    use nix::sys::signal::{SigHandler, SigSet, SigmaskHow, Signal, signal, sigprocmask};
    use nix::sys::stat::{Mode, fstat};
    use std::ffi::CString;
    use std::os::unix::ffi::OsStringExt;

    let own = |fd: std::os::fd::OwnedFd| -> io::Result<std::os::fd::OwnedFd> {
        let st = fstat(&fd)?;
        if st.st_uid == nix::unistd::geteuid().as_raw() && st.st_mode & 0o022 == 0 {
            Ok(fd)
        } else {
            Err(io::Error::other("not the user's own"))
        }
    };
    let step = OFlag::O_PATH | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
    let (dir, name) = SERVER.rsplit_once('/').unwrap_or(("", SERVER));
    let file = open(root, step, Mode::empty())
        .map_err(io::Error::from)
        .and_then(own)
        .and_then(|tree| openat(&tree, dir, step, Mode::empty()).map_err(io::Error::from))
        .and_then(own)
        .and_then(|bin| {
            openat(
                &bin,
                name,
                OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
                Mode::empty(),
            )
            .map_err(io::Error::from)
        })
        .and_then(own);
    let file = match file {
        Ok(file) => file,
        Err(e) => return e,
    };
    let text = |bytes: Vec<u8>| CString::new(bytes).map_err(io::Error::other);
    let args: io::Result<Vec<CString>> = std::env::args_os().map(|a| text(a.into_vec())).collect();
    let env: io::Result<Vec<CString>> = std::env::vars_os()
        .map(|(name, value)| {
            let mut entry = name.into_vec();
            entry.push(b'=');
            entry.extend(value.into_vec());
            text(entry)
        })
        .collect();
    let (args, env) = match (args, env) {
        (Ok(args), Ok(env)) => (args, env),
        (Err(e), _) | (_, Err(e)) => return e,
    };
    // SAFETY: the default disposition, set just before this process is replaced.
    let _ = unsafe { signal(Signal::SIGPIPE, SigHandler::SigDfl) };
    let _ = sigprocmask(SigmaskHow::SIG_SETMASK, Some(&SigSet::empty()), None);
    match nix::unistd::fexecve(&file, &args, &env) {
        Ok(never) => match never {},
        Err(e) => io::Error::from(e),
    }
}

/// Where a tree can go, in order: the user's state home, then the temporary directory.
fn stores(get: impl Fn(&str) -> Option<String>) -> Vec<PathBuf> {
    let state = get(QUARANTINE_VAR)
        .filter(|root| !root.is_empty())
        .map(PathBuf::from)
        .or_else(|| quarantine::root(&get));
    let state = state
        .as_deref()
        .and_then(Path::parent)
        .and_then(|selkies| quarantine::usable(selkies.to_path_buf()))
        .map(|selkies| selkies.join("bundle"));
    let temporary = get("TMPDIR")
        .map(PathBuf::from)
        .and_then(quarantine::usable)
        .unwrap_or_else(|| PathBuf::from("/tmp"))
        .join(format!("selkies-bundle-{}", nix::unistd::geteuid()));
    state.into_iter().chain([temporary]).collect()
}

/// `dir` as a directory of the user's own that no one else can write to, made where there is
/// none.
fn own_dir(dir: &Path) -> io::Result<()> {
    if let Some(parent) = dir.parent() {
        std::fs::create_dir_all(parent)?;
    }
    match DirBuilder::new().mode(0o700).create(dir) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        made => made?,
    }
    if trusted(dir) {
        Ok(())
    } else {
        Err(io::Error::other("another user owns it or can write to it"))
    }
}

/// Whether `dir` is a directory, and no link to one, that the user owns and no one else can
/// write to.
fn trusted(dir: &Path) -> bool {
    std::fs::symlink_metadata(dir).is_ok_and(|meta| {
        meta.is_dir() && meta.uid() == nix::unistd::geteuid().as_raw() && meta.mode() & 0o022 == 0
    })
}

/// The archive that ends an executable.
struct Archive {
    file: File,
    footer: Footer,
    start: u64,
}

impl Archive {
    /// The archive that ends the file at `path`, if one does.
    fn open(path: &Path) -> io::Result<Option<Archive>> {
        let file = File::open(path)?;
        let Some(end) = file.metadata()?.len().checked_sub(FOOTER_LEN as u64) else {
            return Ok(None);
        };
        let mut bytes = [0; FOOTER_LEN];
        file.read_exact_at(&mut bytes, end)?;
        Ok(Footer::parse(&bytes).and_then(|footer| {
            let start = end.checked_sub(footer.len)?;
            Some(Archive {
                file,
                footer,
                start,
            })
        }))
    }

    /// The archive's tree in the first of `stores` that has it or can take it, else why none
    /// can.
    fn unpacked(&self, stores: &[PathBuf]) -> Result<PathBuf, String> {
        let name: String = self
            .footer
            .digest
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let mut errors = Vec::new();
        for store in stores {
            match self.unpacked_in(store, &name) {
                Ok(root) => return Ok(root),
                Err(e) => errors.push(format!("{}: {e}", store.display())),
            }
        }
        Err(errors.join("; "))
    }

    /// The archive's tree at `name` in `store`, written where it is not there.
    fn unpacked_in(&self, store: &Path, name: &str) -> io::Result<PathBuf> {
        own_dir(store)?;
        if statvfs(store)?.flags().contains(FsFlags::ST_NOEXEC) {
            return Err(io::Error::other("programs cannot run from it (noexec)"));
        }
        let root = store.join(name);
        if trusted(&root) {
            return Ok(root);
        }
        // Unique to this call, as a process ID is not where containers share the home
        let new = store.join(format!(".{name}.{:016x}", rand::random::<u64>()));
        DirBuilder::new().mode(0o700).create(&new)?;
        let written = self
            .extract(&new)
            .and_then(|()| std::fs::rename(&new, &root));
        if written.is_err() {
            let _ = std::fs::remove_dir_all(&new);
        }
        match written {
            // Another start's, renamed there first
            Err(_) if trusted(&root) => Ok(root),
            written => written.map(|()| root),
        }
    }

    /// The bundle's server, which `difference` makes of the one the executable starts with.
    fn server(&self, difference: &[u8]) -> io::Result<Vec<u8>> {
        let damaged = || io::Error::other("the server does not match its digest");
        let difference = Server::parse(difference).ok_or_else(damaged)?;
        let mut server = vec![0; usize::try_from(self.start).map_err(io::Error::other)?];
        self.file.read_exact_at(&mut server, 0)?;
        difference.apply(&mut server).ok_or_else(damaged)?;
        if digest::digest(&digest::SHA256, &server).as_ref() != difference.digest {
            return Err(damaged());
        }
        Ok(server)
    }

    /// Write the bundle under `dir`, and have them reach the disk, so that a tree
    /// renamed into place is whole even after a power loss.
    fn extract(&self, dir: &Path) -> io::Result<()> {
        let mut zip = ZipArchive::new(Section {
            file: &self.file,
            start: self.start,
            len: self.footer.len,
            at: 0,
        })?;
        let mut whole = false;
        for index in 0..zip.len() {
            let mut entry = zip.by_index(index)?;
            let path = entry
                .enclosed_name()
                .ok_or_else(|| io::Error::other("a file outside the tree"))?;
            let path = dir.join(path);
            if let Some(parent) = path.parent() {
                DirBuilder::new()
                    .mode(0o700)
                    .recursive(true)
                    .create(parent)?;
            }
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(entry.unix_mode().unwrap_or(0o644) & 0o755)
                .open(&path)?;
            if path == dir.join(SERVER) {
                let mut difference = Vec::new();
                entry.read_to_end(&mut difference)?;
                file.write_all(&self.server(&difference)?)?;
                whole = true;
            } else {
                io::copy(&mut entry, &mut file)?;
            }
        }
        if !whole {
            return Err(io::Error::other("it has no server"));
        }
        let dir = File::open(dir)?;
        // SAFETY: the descriptor is open for the length of the call.
        if unsafe { libc::syncfs(dir.as_raw_fd()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

/// The part of a file an archive is, read as a file of its own.
struct Section<'a> {
    file: &'a File,
    start: u64,
    len: u64,
    at: u64,
}

impl Read for Section<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let left = usize::try_from(self.len.saturating_sub(self.at)).unwrap_or(usize::MAX);
        let want = buf.len().min(left);
        let read = self.file.read_at(&mut buf[..want], self.start + self.at)?;
        self.at += read as u64;
        Ok(read)
    }
}

impl Seek for Section<'_> {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let at = match to {
            SeekFrom::Start(at) => Some(at),
            SeekFrom::End(by) => self.len.checked_add_signed(by),
            SeekFrom::Current(by) => self.at.checked_add_signed(by),
        };
        self.at = at.ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        Ok(self.at)
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;

    use zip::ZipWriter;
    use zip::write::SimpleFileOptions;

    use super::*;

    /// An executable in `dir` that carries `files`, each a path, its data, and its mode.
    fn executable(dir: &Path, files: &[(&str, &[u8], u32)]) -> PathBuf {
        let mut zip = ZipWriter::new(io::Cursor::new(Vec::new()));
        // Stored, so a test finds a file's bytes in it
        let options =
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
        let difference = Server {
            digest: digest::digest(&digest::SHA256, SERVED)
                .as_ref()
                .try_into()
                .unwrap(),
            offset: 6,
            bytes: SERVED[6..11].to_vec(),
        };
        zip.start_file(SERVER, options.unix_permissions(0o755))
            .unwrap();
        zip.write_all(&difference.to_bytes()).unwrap();
        for (path, data, mode) in files {
            zip.start_file(*path, options.unix_permissions(*mode))
                .unwrap();
            zip.write_all(data).unwrap();
        }
        let archive = zip.finish().unwrap().into_inner();
        let footer = Footer {
            digest: [0xab; 32],
            len: archive.len() as u64,
        };
        let path = dir.join("selkies");
        let server = [&SERVED[..6], b"     ", &SERVED[11..]].concat();
        assert_eq!(server.len(), SERVED.len());
        std::fs::write(&path, [server, archive, footer.to_bytes()].concat()).unwrap();
        path
    }

    /// The bundle's server, which the executable starts with but for "with ".
    const SERVED: &[u8] = b"\x7fELF, with PK\x05\x06 in the server's own bytes";

    const FILES: &[(&str, &[u8], u32)] = &[
        ("libexec/selkies/Xvfb", b"a server", 0o755),
        ("share/selkies/xkb/rules/evdev", b"rules", 0o644),
    ];

    #[test]
    fn an_executable_without_a_footer_carries_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("selkies");
        for data in [&b""[..], b"short", &[0; 4096]] {
            std::fs::write(&path, data).unwrap();
            assert!(Archive::open(&path).unwrap().is_none());
        }
        // A footer that claims more than the file holds
        let footer = Footer {
            digest: [0; 32],
            len: 1,
        };
        std::fs::write(&path, footer.to_bytes()).unwrap();
        assert!(Archive::open(&path).unwrap().is_none());
    }

    #[test]
    fn the_carried_files_are_unpacked_once_with_their_modes() {
        let dir = tempfile::tempdir().unwrap();
        let archive = Archive::open(&executable(dir.path(), FILES))
            .unwrap()
            .unwrap();
        let store = dir.path().join("state/selkies/bundle");
        let root = archive.unpacked(std::slice::from_ref(&store)).unwrap();
        assert_eq!(root, store.join("ab".repeat(32)));
        for (path, data, mode) in FILES {
            assert_eq!(&std::fs::read(root.join(path)).unwrap(), data);
            let meta = std::fs::metadata(root.join(path)).unwrap();
            assert_eq!(meta.permissions().mode() & 0o111, mode & 0o111, "{path}");
        }
        let server = root.join(SERVER);
        assert_eq!(std::fs::read(&server).unwrap(), SERVED);
        let meta = std::fs::metadata(&server).unwrap();
        assert_eq!(meta.permissions().mode() & 0o700, 0o700);
        assert!(
            Archive::open(&server).unwrap().is_none(),
            "the unpacked server carries nothing to become"
        );
        std::fs::write(root.join("kept"), "").unwrap();
        assert_eq!(
            archive.unpacked(std::slice::from_ref(&store)).unwrap(),
            root
        );
        assert!(
            root.join("kept").is_file(),
            "the tree there is used as it is"
        );
        let left = std::fs::read_dir(&store).unwrap().count();
        assert_eq!(left, 1, "nothing else is left in the store");
    }

    #[test]
    fn starts_at_once_share_one_whole_tree() {
        let dir = tempfile::tempdir().unwrap();
        let path = executable(dir.path(), FILES);
        let store = dir.path().join("store");
        let barrier = std::sync::Barrier::new(8);
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    let archive = Archive::open(&path).unwrap().unwrap();
                    barrier.wait();
                    let root = archive.unpacked(std::slice::from_ref(&store)).unwrap();
                    for (path, data, _) in FILES {
                        assert_eq!(&std::fs::read(root.join(path)).unwrap(), data);
                    }
                });
            }
        });
        assert_eq!(std::fs::read_dir(&store).unwrap().count(), 1);
    }

    #[test]
    fn a_directory_others_can_write_to_is_passed_over() {
        let dir = tempfile::tempdir().unwrap();
        let archive = Archive::open(&executable(dir.path(), FILES))
            .unwrap()
            .unwrap();
        let [open, linked, own] = ["open", "linked", "own"].map(|name| dir.path().join(name));
        std::fs::create_dir(&open).unwrap();
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o777)).unwrap();
        std::fs::create_dir(dir.path().join("elsewhere")).unwrap();
        std::os::unix::fs::symlink(dir.path().join("elsewhere"), &linked).unwrap();
        let root = archive
            .unpacked(&[open.clone(), linked, own.clone()])
            .unwrap();
        assert!(root.starts_with(&own), "{}", root.display());
        let refused = archive.unpacked(&[open]).unwrap_err();
        assert!(refused.contains("can write to it"), "{refused}");
    }

    #[test]
    fn a_damaged_archive_leaves_nothing_behind() {
        let dir = tempfile::tempdir().unwrap();
        let path = executable(dir.path(), FILES);
        let whole = std::fs::read(&path).unwrap();
        let store = dir.path().join("store");
        // A file in the archive, then the server ahead of it
        for (bytes, error) in [(&b"a server"[..], ""), (b"own bytes", "its digest")] {
            let mut data = whole.clone();
            let at = data.windows(bytes.len()).position(|w| w == bytes).unwrap();
            data[at] ^= 1;
            std::fs::write(&path, data).unwrap();
            let archive = Archive::open(&path).unwrap().unwrap();
            let refused = archive.unpacked(std::slice::from_ref(&store)).unwrap_err();
            assert!(refused.contains(error), "{refused}");
            assert_eq!(std::fs::read_dir(&store).unwrap().count(), 0);
        }
    }

    #[test]
    fn a_quarantined_session_names_the_users_own_store() {
        for pairs in [
            &[("HOME", "/home/u")][..],
            &[("HOME", "/home/u"), ("XDG_STATE_HOME", "/s")],
        ] {
            let get = |name: &str| {
                pairs
                    .iter()
                    .find(|(var, _)| *var == name)
                    .map(|(_, value)| (*value).to_string())
            };
            let full = quarantine::env(quarantine::Mode::Full, get);
            let inside = |name: &str| {
                full.iter()
                    .find(|(var, _)| var == name)
                    .map(|(_, value)| value.clone())
                    .or_else(|| get(name))
            };
            assert_ne!(inside("XDG_STATE_HOME"), get("XDG_STATE_HOME"));
            assert_eq!(stores(get), stores(inside));
        }
        let home = stores(|name| (name == "HOME").then(|| "/home/u".to_string()));
        assert_eq!(home[0], Path::new("/home/u/.local/state/selkies/bundle"));
        assert_eq!(home.len(), 2);
        let homeless = stores(|_| None);
        assert_eq!(homeless.len(), 1);
        assert!(homeless[0].starts_with("/tmp"), "{homeless:?}");
    }

    #[test]
    fn a_store_is_never_a_path_that_names_a_parent() {
        let climbing = stores(|name| match name {
            QUARANTINE_VAR => Some("/s/../t/selkies/quarantine".to_string()),
            "TMPDIR" => Some("/var/../tmp2".to_string()),
            _ => None,
        });
        assert_eq!(climbing.len(), 1, "{climbing:?}");
        assert_eq!(
            climbing[0].parent(),
            Some(Path::new("/tmp")),
            "{climbing:?}"
        );
        let relative = stores(|name| (name == "TMPDIR").then(|| "tmp2".to_string()));
        assert_eq!(
            relative[0].parent(),
            Some(Path::new("/tmp")),
            "{relative:?}"
        );
        let plain = stores(|name| match name {
            QUARANTINE_VAR => Some("/s/selkies/quarantine".to_string()),
            "TMPDIR" => Some("/var/tmp2".to_string()),
            _ => None,
        });
        assert_eq!(plain[0], Path::new("/s/selkies/bundle"));
        assert_eq!(plain[1].parent(), Some(Path::new("/var/tmp2")), "{plain:?}");
    }
}
