/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What a killed server left of its uploads, removed.
//!
//! An upload is written into a staging file beside its destination
//! ([`staging_leaf_name`](super::upload::staging_leaf_name)), which stays where the server is
//! killed on the way. An upload that begins looks through its folder for those, beside itself
//! ([`Swept`]).
//!
//! What goes has the exact form of such a name, is a regular file of this server's user, was last
//! written over [`LEFT_SECONDS`] ago, and is locked by nobody. No link is followed, and each of
//! that but the name is asked of the open file. A server locks a staging file while it has it open
//! ([`open_staging`](super::upload)), so an upload to another server of the same folder is left
//! alone however slow it is. A chunked one has its file open for no longer than each slice takes,
//! and is given up long before the file is old enough.
//!
//! On Windows the age alone decides: a lock would keep the next slice of an upload out while the one
//! before it is let go of, and an upload that wrote nothing for that long is given up.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;
use selkies_confine::{Handle, dir};

use super::pacing::monotonic;
use super::upload::UPLOAD_STAGING_PREFIX;

/// The age a staging file is taken for left at, in seconds since it was last written.
const LEFT_SECONDS: i64 = 24 * 3600;
/// How long a folder is not looked through again, in seconds.
const SWEPT_SECONDS: f64 = 3600.0;

/// The folders looked through, and when.
#[derive(Default)]
pub(crate) struct Swept(Mutex<HashMap<PathBuf, f64>>);

impl Swept {
    /// Look through the folder an upload to `dest` goes in, held as `dir`, unless that was done
    /// within [`SWEPT_SECONDS`]. The upload does not wait for it.
    pub fn beside(&self, dest: &Path, dir: &Arc<Handle>) {
        let Some(folder) = dest.parent() else {
            return;
        };
        {
            let mut swept = self.0.lock();
            let now = monotonic();
            swept.retain(|_, at| now - *at < SWEPT_SECONDS);
            if swept.contains_key(folder) {
                return;
            }
            swept.insert(folder.to_path_buf(), now);
        }
        let dir = dir.clone();
        let since = SystemTime::now().duration_since(UNIX_EPOCH);
        if let Some(now) = since.ok().and_then(|s| i64::try_from(s.as_secs()).ok()) {
            tokio::task::spawn_blocking(move || sweep(&dir, now, us()));
        }
    }
}

/// Whether `name` is one a staging file has.
fn is_staging(name: &str) -> bool {
    let random = name
        .strip_prefix(UPLOAD_STAGING_PREFIX)
        .and_then(|rest| rest.strip_suffix(".part"));
    random.is_some_and(|random| {
        random.len() == 16
            && random
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
}

/// This server's user.
#[cfg(target_os = "linux")]
fn us() -> u32 {
    nix::unistd::geteuid().as_raw()
}

/// Nobody is told apart by a number on Windows.
#[cfg(windows)]
fn us() -> u32 {
    0
}

/// Whether `file` is `uid`'s, and no server writes it.
#[cfg(target_os = "linux")]
fn is_nobodys(file: &std::fs::File, uid: u32) -> bool {
    use std::os::unix::fs::MetadataExt;
    file.metadata().is_ok_and(|of| of.uid() == uid) && file.try_lock().is_ok()
}

#[cfg(windows)]
fn is_nobodys(_: &std::fs::File, _: u32) -> bool {
    true
}

/// Whether the file `name` in `dir` is one an upload of `uid`'s left, at `now` (seconds since the
/// Unix epoch).
fn is_left(dir: &Handle, name: &str, now: i64, uid: u32) -> bool {
    let Ok((file, status)) = dir::open_file(dir, name.as_ref()) else {
        return false;
    };
    now - status.mtime.0 > LEFT_SECONDS && is_nobodys(&file, uid)
}

/// Remove what uploads of `uid`'s left in `dir` (module docs).
fn sweep(dir: &Handle, now: i64, uid: u32) {
    let Ok(entries) = dir::entries(dir) else {
        return;
    };
    for (name, _) in entries {
        if let Some(name) = name.to_str().filter(|name| is_staging(name))
            && is_left(dir, name, now, uid)
            && dir::remove_file(dir, name).is_ok()
        {
            log::info!(target: "server", "Removed {name}, which an earlier upload left");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs::File;
    use std::time::Duration;

    use super::super::FileRoot;
    use super::super::testing::{Recorder, Who, call, scratch, state};
    #[cfg(target_os = "linux")]
    use super::super::upload::{open_staging, staging_leaf_name};
    use super::*;

    const OLD: &str = ".selkies-upload-00112233445566aa.part";

    fn put(folder: &Path, name: &str, hours: u64) -> File {
        let file = File::create(folder.join(name)).unwrap();
        let at = SystemTime::now() - Duration::from_secs(hours * 3600);
        file.set_modified(at).unwrap();
        file
    }

    fn names(folder: &Path) -> Vec<String> {
        let entries = std::fs::read_dir(folder).unwrap();
        let mut names: Vec<_> = entries
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    fn held(folder: &Path) -> Arc<Handle> {
        let root = FileRoot::new(folder.to_path_buf());
        Arc::new(root.open_dir_fd(&[], false).unwrap())
    }

    fn now() -> i64 {
        let since = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        i64::try_from(since.as_secs()).unwrap()
    }

    #[test]
    fn what_a_killed_server_left_goes_and_nothing_else() {
        let root = scratch("selkies-left");
        put(&root, OLD, 25);
        put(&root, ".selkies-upload-00112233445566bb.part", 23);
        #[cfg(target_os = "linux")]
        let used = put(&root, ".selkies-upload-00112233445566cc.part", 25);
        #[cfg(target_os = "linux")]
        used.try_lock().unwrap();
        put(&root, "old.txt", 25);
        for name in [
            ".selkies-upload-notes.part",
            ".selkies-upload-00112233445566AA.part",
            ".selkies-upload-00112233445566aa.part.txt",
        ] {
            put(&root, name, 25);
        }
        #[cfg(target_os = "linux")]
        let link = ".selkies-upload-00112233445566dd.part";
        #[cfg(target_os = "linux")]
        std::os::unix::fs::symlink(root.join("old.txt"), root.join(link)).unwrap();
        let folder = ".selkies-upload-00112233445566ee.part";
        std::fs::create_dir(root.join(folder)).unwrap();
        let mut kept = names(&root);
        let dir = held(&root);
        let uid = us();
        #[cfg(target_os = "linux")]
        {
            sweep(&dir, now(), uid + 1);
            assert_eq!(names(&root), kept, "another user's");
        }
        sweep(&dir, now(), uid);
        kept.retain(|name| name != OLD);
        assert_eq!(names(&root), kept);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn an_upload_under_way_is_not_left_however_old_it_looks() {
        let root = scratch("selkies-left-open");
        let dir = held(&root);
        let leaf = staging_leaf_name();
        let (later, uid) = (i64::MAX / 2, us());
        for append in [false, true] {
            let writing = open_staging(&dir, &leaf, append).await.unwrap();
            sweep(&dir, later, uid);
            assert!(root.join(&leaf).exists());
            drop(writing);
        }
        sweep(&dir, later, uid);
        assert!(names(&root).is_empty());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn an_upload_clears_its_folder_once_in_a_while() {
        let root = scratch("selkies-left-beside");
        let state = state(&root, Arc::new(Recorder::default()));
        let folder = root.join("sub");
        std::fs::create_dir(&folder).unwrap();
        let upload = async || {
            let post = axum::http::Method::POST;
            let headers = [("x-upload-path", "sub/new.txt")];
            let (status, ..) = call(&state, Who::Controller, post, "/upload", &headers, "a").await;
            assert_eq!(status.as_u16(), 200);
        };
        put(&folder, OLD, 25);
        upload().await;
        for _ in 0..500 {
            if names(&folder) == ["new.txt"] {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(names(&folder), ["new.txt"]);
        put(&folder, OLD, 25);
        upload().await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(names(&folder), [OLD, "new.txt"], "not at every file");
        std::fs::remove_dir_all(&root).unwrap();
    }
}
