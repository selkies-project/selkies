/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What the file routes list of a directory the confinement opened, and the confinement itself:
//! `selkies-confine`, whose types a path a request names becomes before anything acts on it.

use std::fs::Metadata;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

#[cfg(test)]
pub(crate) use selkies_confine::seam;
pub use selkies_confine::{Confined, FileRoot, Pinned, WalkError, file_parts, realpath};

/// The most entries the file manager's JSON listing returns for one folder: a folder past it
/// is refused rather than listed in part, and no request can make the server stat and
/// serialize an unbounded directory.
pub const FILE_LISTING_MAX_ENTRIES: usize = 50_000;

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
/// through the descriptor that pinned it ([`Pinned::proc_path`]), never by its name.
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
        let mut name = entry.file_name().as_bytes().to_vec();
        if is_dir {
            name.push(b'/');
        }
        entries.push(IndexItem {
            name,
            size: if is_dir {
                "-".into()
            } else {
                format!("{:.1} KB", stat.len() as f64 / 1024.0)
            },
            mtime: local_time(stat.mtime(), stat.mtime_nsec())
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
/// the pinned directory through its `/proc/self/fd` path, the descriptor the confinement
/// opened, never a name that could have been swapped since the path was validated.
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
    for entry in std::fs::read_dir(format!("/proc/self/fd/{}", dir_fd.as_raw_fd()))? {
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
        entries.push(BrowseEntry {
            size: if is_dir { None } else { Some(stat.len()) },
            mtime: isoformat(stat.mtime(), stat.mtime_nsec()),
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
