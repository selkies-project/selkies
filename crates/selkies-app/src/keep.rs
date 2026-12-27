/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! Files the client puts on this device: what is downloaded from a session, and the diagnostics.
//!
//! The names come from a server, so only their last part is used, without what a file system or a
//! shell could take for something else, and nothing that is there is overwritten.
//!
//! What comes from a session is written as it comes ([`Arriving`]), beside the name it gets once it is
//! whole. One that is cut short leaves nothing behind, and one whose folder is full or gone goes on in
//! another, with what has come of it. A server's file never takes the last of a disk's room, which the
//! system and other programs need. What a program that was killed left unfinished is removed by a later
//! one ([`clear_downloads`]).

use std::fs::{File, OpenOptions};
use std::io::{self, ErrorKind, Read as _, Seek as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Once;
use std::time::Duration;

/// The longest name a file is given, in bytes.
const LONGEST_NAME: usize = 200;
/// What the name of a file ends with until it is whole, which no other program gives its own.
const UNFINISHED: &str = ".selkies-part";
/// How long nothing was written to an unfinished file before it is nobody's.
const ABANDONED: Duration = Duration::from_secs(24 * 60 * 60);
/// The room that is left on a disk, or a twentieth of a small one.
const SPARE: u64 = 1 << 30;
/// How many bytes come between two looks at the room.
const LOOKED_AT: u64 = 16 << 20;

/// The folder downloads go in. A Linux desktop that never named its folders has none by the book, but
/// mostly one of that name.
pub fn downloads() -> PathBuf {
    if cfg!(test) {
        return std::env::temp_dir().join("selkies-app-test-downloads");
    }
    #[cfg(any(target_os = "android", target_os = "ios"))]
    if let Some(folder) = crate::kept_phone::folder() {
        return folder;
    }
    dirs::download_dir()
        .or_else(|| {
            let home = dirs::home_dir()?;
            let named = home.join("Downloads");
            Some(if named.is_dir() { named } else { home })
        })
        .unwrap_or_else(std::env::temp_dir)
}

/// The name a file from a server is given here.
pub fn local_name(remote: &str) -> String {
    let last = remote.rsplit(['/', '\\']).next().unwrap_or_default();
    let kept: String = last
        .chars()
        .map(|c| {
            let odd = c.is_control()
                || matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*')
                || matches!(c, '\u{61c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
            if odd { '_' } else { c }
        })
        .collect();
    let kept = kept.trim().trim_matches('.');
    // Windows drops these from the end of a name, which would then be another one.
    let kept = cut(kept, LONGEST_NAME).trim_end_matches(['.', ' ']);
    if kept.is_empty() {
        "download".to_owned()
    } else if is_device(kept) {
        format!("_{kept}")
    } else if cfg!(windows) && is_acted_on(kept) {
        format!("{kept}.download")
    } else {
        kept.to_owned()
    }
}

/// Whether Explorer reads a file of this name as soon as its folder is shown, and fetches the icon it
/// names from any computer, which is told the user's login by that. A browser renames them too.
fn is_acted_on(name: &str) -> bool {
    const KINDS: [&str; 9] = [
        "desktop.ini",
        ".lnk",
        ".local",
        ".scf",
        ".url",
        ".library-ms",
        ".search-ms",
        ".searchconnector-ms",
        ".theme",
    ];
    let name = name.to_ascii_lowercase();
    KINDS.iter().any(|kind| name.ends_with(kind))
}

/// The beginning of `text` in whole characters, at most `most` bytes of it.
pub fn cut(text: &str, most: usize) -> &str {
    let mut end = text.len().min(most);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// Whether Windows takes a name for a device, whatever ending it has.
fn is_device(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or_default().trim_end();
    let stem = stem.to_ascii_uppercase();
    let mut port = stem.chars();
    let numbered = matches!(
        port.by_ref().take(3).collect::<String>().as_str(),
        "COM" | "LPT"
    ) && matches!(
        port.next(),
        Some('0'..='9' | '\u{b9}' | '\u{b2}' | '\u{b3}')
    ) && port.next().is_none();
    numbered
        || matches!(
            stem.as_str(),
            "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
        )
}

/// Marks a file as one that came from elsewhere, as a browser does, so that Windows and macOS ask
/// before it runs. On a file system that cannot hold the mark, the file is kept without it.
pub fn mark_as_foreign(path: &Path) {
    #[cfg(windows)]
    {
        let mut stream = path.as_os_str().to_owned();
        stream.push(":Zone.Identifier");
        let _ = std::fs::write(stream, "[ZoneTransfer]\r\nZoneId=3\r\n");
    }
    #[cfg(target_os = "macos")]
    quarantine(path);
    #[cfg(not(any(windows, target_os = "macos")))]
    let _ = path;
}

/// Sets the mark macOS keeps of a download: flags that say it is one and was not yet let run, the time
/// in hexadecimal seconds, and what brought it.
#[cfg(target_os = "macos")]
fn quarantine(path: &Path) {
    use rustix::fs::{XattrFlags, setxattr};
    use std::time::{SystemTime, UNIX_EPOCH};

    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    let mark = format!("0081;{:08x};Selkies;", now.unwrap_or_default().as_secs());
    let none = XattrFlags::empty();
    if let Err(e) = setxattr(path, "com.apple.quarantine", mark.as_bytes(), none) {
        log::debug!(target: "files", "{} is kept without its mark: {e}", path.display());
    }
}

/// Opens a new file called `name` in `folder`, numbered where that name is taken.
fn open_new(folder: &Path, name: &str) -> io::Result<(File, PathBuf)> {
    let (stem, dot, end) = match name.rfind('.') {
        Some(at) if at > 0 => (&name[..at], ".", &name[at + 1..]),
        _ => (name, "", ""),
    };
    for n in 0..1_000 {
        let path = folder.join(if n == 0 {
            name.to_owned()
        } else {
            format!("{stem} ({n}){dot}{end}")
        });
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            opened => return opened.map(|file| (file, path)),
        }
    }
    Err(io::Error::from(ErrorKind::AlreadyExists))
}

/// How many bytes are free for this user on the disk a folder is on, and how many it has in all; `None`
/// where the system does not say.
type Space = fn(&Path) -> Option<(u64, u64)>;

#[cfg(unix)]
fn space_of(folder: &Path) -> Option<(u64, u64)> {
    let disk = rustix::fs::statvfs(folder).ok()?;
    let bytes = |blocks: u64| blocks.saturating_mul(disk.f_frsize);
    Some((bytes(disk.f_bavail), bytes(disk.f_blocks)))
}

#[cfg(windows)]
fn space_of(folder: &Path) -> Option<(u64, u64)> {
    use std::os::windows::ffi::OsStrExt as _;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

    let folder: Vec<u16> = folder.as_os_str().encode_wide().chain([0]).collect();
    let (mut free, mut all) = (0, 0);
    let unasked = std::ptr::null_mut();
    // SAFETY: the name ends in a zero, and what is written to outlives the call.
    let told =
        unsafe { GetDiskFreeSpaceExW(folder.as_ptr(), &raw mut free, &raw mut all, unasked) };
    (told != 0).then_some((free, all))
}

#[cfg(not(any(unix, windows)))]
fn space_of(_: &Path) -> Option<(u64, u64)> {
    None
}

/// Whether `bytes` more leave enough of the disk `folder` is on.
fn has_room(space: Space, folder: &Path, bytes: u64) -> io::Result<()> {
    let Some((free, all)) = space(folder).filter(|(_, all)| *all > 0) else {
        return Ok(());
    };
    if free >= SPARE.min(all / 20).saturating_add(bytes) {
        return Ok(());
    }
    let why = format!("{} has only {} MB left", folder.display(), free / 1_000_000);
    Err(io::Error::new(ErrorKind::StorageFull, why))
}

/// Removes, once in each run of the program, what others that were killed left unfinished among the
/// downloads.
pub fn clear_downloads() {
    static CLEARED: Once = Once::new();
    CLEARED.call_once(|| remove_unfinished(&downloads()));
}

/// Removes what programs that were killed left unfinished in `folder`, once nothing was written to it
/// for a day: another client may be at it.
fn remove_unfinished(folder: &Path) {
    for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
        let old = || {
            let kind = entry.metadata().ok().filter(std::fs::Metadata::is_file)?;
            kind.modified().ok()?.elapsed().ok()
        };
        if entry.file_name().to_string_lossy().ends_with(UNFINISHED)
            && old().is_some_and(|old| old > ABANDONED)
        {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// A file on its way here. Where it is let go before it is whole, what came of it is removed.
#[derive(Debug)]
pub struct Arriving {
    /// The file and where it is, until it is whole.
    file: Option<(File, PathBuf)>,
    /// The folder it is in, before those that are left to try.
    folders: Vec<PathBuf>,
    name: String,
    came: u64,
    /// What tells of the room, where the file is a server's.
    space: Option<Space>,
    /// How many bytes have come when the room is looked at again.
    look_at: u64,
}

impl Arriving {
    /// Makes sure of a place for what the server calls `remote` and says has `size` bytes, in the
    /// first of `folders` that has room for it. Blocking.
    ///
    /// The room is made sure of by writing as much, since a disk that is full, or a share whose user
    /// may have no more on it, tells only then. As the file comes, a disk with too little left counts
    /// as full.
    ///
    /// # Errors
    ///
    /// Where none of the folders can be written or has the room; what is wrong with the last.
    pub fn begin(folders: &[PathBuf], remote: &str, size: u64) -> io::Result<Self> {
        Self::within(folders, remote, size, Some(space_of))
    }

    fn within(
        folders: &[PathBuf],
        remote: &str,
        size: u64,
        space: Option<Space>,
    ) -> io::Result<Self> {
        let mut arriving = Self {
            file: None,
            folders: folders.to_vec(),
            name: local_name(remote),
            came: 0,
            space,
            look_at: LOOKED_AT,
        };
        arriving.settle(size, |file| {
            io::copy(&mut io::repeat(0).take(size), file)?;
            file.sync_all()?;
            file.rewind()
        })?;
        Ok(arriving)
    }

    /// Opens a file in the first folder where `fill` can write the `size` bytes that are to be in it.
    fn settle(
        &mut self,
        size: u64,
        mut fill: impl FnMut(&mut File) -> io::Result<()>,
    ) -> io::Result<()> {
        let mut failed = io::Error::from(ErrorKind::NotFound);
        while let Some(folder) = self.folders.first().cloned() {
            let opened = std::fs::create_dir_all(&folder)
                .and_then(|()| self.has_room(&folder, size))
                .and_then(|()| open_new(&folder, &format!("{}{UNFINISHED}", self.name)));
            match opened {
                Ok((mut file, path)) => {
                    let filled = fill(&mut file);
                    self.file = Some((file, path));
                    match filled {
                        Ok(()) => return Ok(()),
                        Err(e) => failed = e,
                    }
                    self.remove();
                }
                Err(e) => failed = e,
            }
            log::warn!(target: "files", "{} takes no file: {failed}", folder.display());
            self.folders.remove(0);
        }
        Err(failed)
    }

    /// Goes on in the next folder, with what has come so far and `part` behind it.
    fn move_on(&mut self, part: &[u8], failed: io::Error) -> io::Result<()> {
        let Some((written, path)) = self.file.take() else {
            return Err(failed);
        };
        drop(written);
        log::warn!(target: "files", "{} is written elsewhere: {failed}", path.display());
        let came = self.came;
        self.folders.remove(0);
        let moved = if self.folders.is_empty() {
            Err(failed)
        } else {
            self.settle(came.saturating_add(part.len() as u64), |file| {
                let mut before = File::open(&path)?.take(came);
                if io::copy(&mut before, file)? < came {
                    return Err(io::Error::from(ErrorKind::UnexpectedEof));
                }
                file.write_all(part)
            })
        };
        let _ = std::fs::remove_file(&path);
        moved
    }

    fn has_room(&self, folder: &Path, bytes: u64) -> io::Result<()> {
        self.space
            .map_or(Ok(()), |space| has_room(space, folder, bytes))
    }

    /// Writes the next part. Blocking.
    ///
    /// # Errors
    ///
    /// Where no folder is left that takes it.
    pub fn write(&mut self, part: &[u8]) -> io::Result<()> {
        let size = part.len() as u64;
        let room = match self.folders.first() {
            Some(folder) if self.came + size >= self.look_at => {
                self.look_at = self.came + size + LOOKED_AT;
                self.has_room(folder, size)
            }
            _ => Ok(()),
        };
        let Some((file, _)) = self.file.as_mut() else {
            return Err(io::Error::from(ErrorKind::NotFound));
        };
        // What a write that failed left behind it is past what counts as having come.
        if let Err(e) = room.and_then(|()| file.write_all(part)) {
            self.move_on(part, e)?;
        }
        self.came += size;
        Ok(())
    }

    /// Gives the file its name, now that it is whole, and returns where it is. Blocking.
    ///
    /// # Errors
    ///
    /// Where no folder is left that takes it.
    pub fn finish(mut self) -> io::Result<PathBuf> {
        loop {
            match self.named() {
                Ok(path) => {
                    self.file = None;
                    return Ok(path);
                }
                Err(e) => self.move_on(&[], e)?,
            }
        }
    }

    fn named(&self) -> io::Result<PathBuf> {
        let Some(((file, from), folder)) = self.file.as_ref().zip(self.folders.first()) else {
            return Err(io::Error::from(ErrorKind::NotFound));
        };
        // It may be smaller than it was said to be.
        file.set_len(self.came)?;
        file.sync_all()?;
        mark_as_foreign(from);
        let (_, path) = open_new(folder, &self.name)?;
        std::fs::rename(from, &path).inspect_err(|_| {
            let _ = std::fs::remove_file(&path);
        })?;
        Ok(path)
    }

    /// Removes what has come.
    fn remove(&mut self) {
        if let Some((file, path)) = self.file.take() {
            drop(file);
            let _ = std::fs::remove_file(path);
        }
    }
}

impl Drop for Arriving {
    fn drop(&mut self) {
        self.remove();
    }
}

/// Writes `bytes` of this program's own into `folder`, called `name`, and returns where they are.
pub fn keep(folder: &Path, name: &str, bytes: &[u8]) -> io::Result<PathBuf> {
    let mut file = Arriving::within(&[folder.to_owned()], name, 0, None)?;
    file.write(bytes)?;
    file.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_servers_name_stays_in_the_folder_and_shows_what_it_is() {
        assert_eq!(local_name("../../.bashrc"), "bashrc");
        assert_eq!(local_name("a\\..\\report.pdf"), "report.pdf");
        assert_eq!(local_name("gpj\u{202e}.exe\n"), "gpj_.exe_");
        assert_eq!(local_name("fdp\u{61c}.sh"), "fdp_.sh");
        assert_eq!(local_name("docs/"), "download");
        assert_eq!(local_name("setup.exe. . "), "setup.exe");
        assert_eq!(
            local_name(&format!("{}. x", "a".repeat(199))),
            "a".repeat(199)
        );
        for device in [
            "con",
            "NUL.txt",
            "Aux.tar.gz",
            "com1",
            "LPT9.log",
            "COM\u{b9}",
            "nul .txt",
        ] {
            assert_eq!(local_name(device), format!("_{device}"));
        }
        for name in ["console.log", "com10", "company", "null"] {
            assert_eq!(local_name(name), name);
        }
        assert_eq!(local_name(&"한".repeat(300)).len(), 198);
    }

    #[test]
    fn a_file_explorer_reads_by_itself_is_known_by_its_name() {
        for name in [
            "a.lnk",
            "Bill.pdf.URL",
            "x.SCF",
            "Desktop.ini",
            "a.library-ms",
        ] {
            assert!(is_acted_on(name), "{name}");
            let kept = local_name(name);
            assert_eq!(kept.ends_with(".download"), cfg!(windows), "{kept}");
        }
        for name in ["bill.pdf", "lnk", "url.txt", "a.lnk.txt", "setup.ini"] {
            assert!(!is_acted_on(name), "{name}");
        }
    }

    #[test]
    fn nothing_that_is_there_is_overwritten() {
        let folder = std::env::temp_dir().join(format!("selkies-keep-{}", std::process::id()));
        let first = keep(&folder, "x/notes.txt", b"one").expect("written");
        let second = keep(&folder, "y/notes.txt", b"two").expect("written");
        assert_eq!(
            second.file_name().and_then(|n| n.to_str()),
            Some("notes (1).txt")
        );
        assert_eq!(std::fs::read(&first).expect("read"), b"one");
        std::fs::remove_dir_all(&folder).expect("removed");
    }

    fn folder(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("selkies-arriving-{name}-{}", std::process::id()))
    }

    fn names(folder: &Path) -> Vec<String> {
        let entries = std::fs::read_dir(folder).expect("a folder").flatten();
        let mut names: Vec<String> = entries
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn a_file_has_its_name_once_it_is_whole_and_leaves_nothing_before() {
        let folder = folder("whole");
        let folders = [folder.clone()];
        let mut file = Arriving::begin(&folders, "a/bill.pdf", 9).expect("begun");
        file.write(b"one").expect("written");
        assert_eq!(names(&folder), ["bill.pdf.selkies-part"]);
        let path = file.finish().expect("whole");
        // It was said to have nine bytes.
        assert_eq!(std::fs::read(&path).expect("read"), b"one");
        let mut cut_off = Arriving::begin(&folders, "bill.pdf", 0).expect("begun");
        cut_off.write(b"tw").expect("written");
        drop(cut_off);
        assert_eq!(names(&folder), ["bill.pdf"]);
        std::fs::remove_dir_all(&folder).expect("removed");
    }

    #[test]
    fn a_file_goes_on_elsewhere_where_its_folder_takes_no_more() {
        let root = folder("elsewhere");
        std::fs::create_dir_all(&root).expect("made");
        let no_folder = root.join("file");
        std::fs::write(&no_folder, b"").expect("written");
        let (first, second) = (root.join("first"), root.join("second"));
        let folders = [no_folder.clone(), first.clone(), second.clone()];
        let mut file = Arriving::begin(&folders, "bill.pdf", 6).expect("begun");
        file.write(b"one").expect("written");
        assert_eq!(names(&first), ["bill.pdf.selkies-part"]);
        // A file that is open for reading alone refuses what is written, as one on a full disk does.
        let refuses = |file: &mut Arriving| {
            let (open, path) = file.file.as_mut().expect("a file");
            *open = File::open(path).expect("opened");
        };
        refuses(&mut file);
        file.write(b"two").expect("written elsewhere");
        file.write(b"three").expect("written");
        let path = file.finish().expect("whole");
        assert_eq!(path, second.join("bill.pdf"));
        assert_eq!(std::fs::read(&path).expect("read"), b"onetwothree");
        assert!(names(&first).is_empty());

        let mut file = Arriving::begin(&folders[1..2], "last.pdf", 0).expect("begun");
        refuses(&mut file);
        assert!(file.write(b"one").is_err());
        assert!(file.finish().is_err());
        assert!(names(&first).is_empty());
        assert!(Arriving::begin(&[no_folder], "a", 0).is_err());
        std::fs::remove_dir_all(&root).expect("removed");
    }

    #[test]
    fn a_servers_file_leaves_a_disk_some_room() {
        // What is left of 100 GiB, by the folder's name.
        const LEFT: Space = |folder| {
            let name = folder.file_name()?.to_str()?;
            Some((name.parse::<u64>().ok()? << 20, 100 << 30))
        };
        let root = folder("room");
        let (little, enough) = (root.join("1023"), root.join("1024"));
        let begin = |folders: &[&PathBuf], size| {
            let folders: Vec<PathBuf> = folders.iter().map(|&folder| folder.clone()).collect();
            Arriving::within(&folders, "a.iso", size, Some(LEFT))
        };
        let why = begin(&[&little], 0).expect_err("too little left");
        assert_eq!(why.kind(), ErrorKind::StorageFull);
        assert!(
            why.to_string().ends_with("1023 has only 1072 MB left"),
            "{why}"
        );
        assert!(begin(&[&enough], 1).is_err(), "it would be too little");
        assert!(names(&little).is_empty() && names(&enough).is_empty());

        // More comes than was said: it is stopped as it does, and nothing of it stays.
        let mut file = begin(&[&little, &enough], 0).expect("the second has room");
        let part = vec![7; 1 << 20];
        let came = (0..).take_while(|_| file.write(&part).is_ok()).count();
        assert_eq!(came, 15, "until the first look");
        drop(file);
        assert!(names(&enough).is_empty());
        // A small disk has a twentieth left, and one that does not say what it has is not asked.
        let small: Space = |_| Some((60 << 20, 1 << 30));
        assert!(has_room(small, &root, 8 << 20).is_ok());
        assert!(has_room(small, &root, 9 << 20).is_err());
        assert!(has_room(|_| Some((0, 0)), &root, 1).is_ok());
        assert!(has_room(|_| None, &root, 1).is_ok());
        let (free, all) = space_of(&root).expect("this system says");
        assert!(free <= all && all > 0);
        std::fs::remove_dir_all(&root).expect("removed");
    }

    #[test]
    fn what_a_killed_program_left_goes_after_a_day_and_nothing_else_does() {
        let folder = folder("unfinished");
        std::fs::create_dir_all(&folder).expect("made");
        let write = |name: &str, days: u32| {
            let file = File::create(folder.join(name)).expect("made");
            let at = std::time::SystemTime::now() - ABANDONED * days;
            file.set_modified(at - Duration::from_secs(1)).expect("set");
        };
        write("old.iso.selkies-part", 1);
        write("old.iso (1).selkies-part", 9);
        write("new.iso.selkies-part", 0);
        write("a browser's.part", 9);
        write("whole.iso", 9);
        remove_unfinished(&folder);
        let left = ["a browser's.part", "new.iso.selkies-part", "whole.iso"];
        assert_eq!(names(&folder), left);
        std::fs::remove_dir_all(&folder).expect("removed");
    }
}
