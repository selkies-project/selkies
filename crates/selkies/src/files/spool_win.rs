/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The print spool on Windows: a virtual printer the user has writes documents into it, and each is
//! announced once it is whole.
//!
//! The directory is looked at every half second rather than watched: a document that is whole is told
//! by two looks that find it the same and by an open that lets nobody else write, which fails while
//! the program that prints still has it open. Notifications tell neither, and leave out what comes
//! faster than they are read.

use std::collections::HashMap;
use std::fs::OpenOptions;
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use windows::Win32::Storage::FileSystem::FILE_SHARE_READ;

use super::printing::{OnDocument, SETTLE_SECONDS, pending};

/// What a look finds of a document.
type Look = (u64, Option<SystemTime>);

/// Announces each document that lands whole in the spool.
pub struct SpoolWatcher {
    task: tokio::task::JoinHandle<()>,
}

impl SpoolWatcher {
    /// Watch `spool`, creating it where missing, and call `on_document` for each whole file whose
    /// name `accepts` takes. What is in it already is not announced.
    #[expect(
        clippy::disallowed_methods,
        reason = "the operator's print spool, created when its configured watcher starts"
    )]
    pub fn start(
        spool: PathBuf,
        accepts: fn(&str) -> bool,
        on_document: OnDocument,
    ) -> std::io::Result<SpoolWatcher> {
        if spool.as_os_str().is_empty() {
            return Err(std::io::ErrorKind::NotFound.into());
        }
        std::fs::create_dir_all(&spool)?;
        let mut seen: HashMap<String, (Look, bool)> = looked(&spool)
            .map(|(name, look)| (name, (look, true)))
            .collect();
        let task = tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs_f64(SETTLE_SECONDS)).await;
                let dir = spool.clone();
                let before = std::mem::take(&mut seen);
                let Ok((now, whole)) =
                    tokio::task::spawn_blocking(move || settle(&dir, before)).await
                else {
                    return;
                };
                seen = now;
                for (name, size) in whole {
                    if accepts(&name) {
                        on_document(&name, size);
                    }
                }
            }
        });
        Ok(SpoolWatcher { task })
    }

    /// Stop watching.
    pub fn stop(&mut self) {
        self.task.abort();
    }
}

impl Drop for SpoolWatcher {
    fn drop(&mut self) {
        self.stop();
    }
}

/// The documents in `spool` as this look finds them.
fn looked(spool: &Path) -> impl Iterator<Item = (String, Look)> {
    pending(spool).into_iter().map(|(name, size)| {
        let written = std::fs::metadata(spool.join(&name)).and_then(|m| m.modified());
        (name, (size, written.ok()))
    })
}

/// What `spool` holds now against what the look before found, with whether each was announced, and
/// the documents that became whole since.
#[expect(clippy::type_complexity, reason = "the two halves of one look")]
fn settle(
    spool: &Path,
    before: HashMap<String, (Look, bool)>,
) -> (HashMap<String, (Look, bool)>, Vec<(String, u64)>) {
    let mut whole = Vec::new();
    let now = looked(spool)
        .map(|(name, look)| {
            let (same, announced) = before
                .get(&name)
                .map_or((false, false), |(old, told)| (*old == look, *told));
            let done = same && (announced || unwritten(&spool.join(&name)));
            if done && !announced {
                whole.push((name.clone(), look.0));
            }
            (name, (look, done))
        })
        .collect();
    (now, whole)
}

/// Whether nobody has `path` open to write.
#[expect(
    clippy::disallowed_methods,
    reason = "a document the look found in the operator's print spool"
)]
fn unwritten(path: &Path) -> bool {
    let mut alone = OpenOptions::new();
    alone.read(true).share_mode(FILE_SHARE_READ.0);
    alone.open(path).is_ok()
}

/// The queue of a host that has no print scheduler to run one.
pub struct PrintQueue;

impl PrintQueue {
    /// A queue for `spool` that never runs.
    pub fn new(_spool: PathBuf) -> Self {
        PrintQueue
    }

    /// The configured name, which nothing shows.
    pub fn with_name(self, _configured: &str) -> Self {
        self
    }

    /// Never starts one.
    pub async fn start(&mut self) -> bool {
        log::info!(
            target: "printing",
            "No printer of Selkies' own on Windows; what another printer writes into the spool is handed over"
        );
        false
    }

    /// Nothing was started.
    pub async fn stop(&mut self) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_document_is_whole_once_and_when_nobody_writes_it() {
        let spool = tempfile::tempdir().unwrap();
        let path = spool.path().join("a.pdf");
        let mut writer = std::fs::File::create(&path).unwrap();
        std::io::Write::write_all(&mut writer, b"%PDF").unwrap();
        let (seen, whole) = settle(spool.path(), HashMap::new());
        assert!(whole.is_empty(), "seen once");
        let (seen, whole) = settle(spool.path(), seen);
        assert!(whole.is_empty(), "still open");
        drop(writer);
        let (seen, whole) = settle(spool.path(), seen);
        assert_eq!(whole, [("a.pdf".to_string(), 4)]);
        let (seen, whole) = settle(spool.path(), seen);
        assert!(whole.is_empty(), "announced once");
        std::fs::write(&path, b"%PDF again").unwrap();
        let (seen, _) = settle(spool.path(), seen);
        let (_, whole) = settle(spool.path(), seen);
        assert_eq!(whole, [("a.pdf".to_string(), 10)], "printed again");
    }
}
