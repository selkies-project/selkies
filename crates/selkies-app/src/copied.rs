/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The files copied in a session, taken for this device's clipboard to name.
//!
//! They are offered in a notice and go, once the user asks for them, into a private folder. Each offer
//! has a number, which the answer to its notice says, so that an old notice never takes the files of a
//! newer copy ([`Copies`]). While they come, the notice says how much has, and ends it. One copy is
//! taken at a time: a newer one is offered after it, the newest alone.
//!
//! The files have their bounds in number, in bytes, and each in time, and a file is no larger than it
//! was announced. What came is kept where another did not, and only what is missing is offered again.
//! The folder goes as the program ends, or, where it was cut short, as it starts the next time.

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use selkies_client_core::ClientCoreError;
use selkies_client_core::http::{SelkiesHttpClient, Source};
use serde_json::Value;
use tokio::task::AbortHandle;

use crate::taken::{blocking, last, size_label, some_names, take_counted};

/// The most files of one copy that are taken, which is what a server announces.
const MOST_COPIED: usize = 100;
/// The most bytes the files of one copy have in all.
const MOST_COPIED_BYTES: u64 = 4 << 30;
/// The most bytes of a file whose size the server did not say.
const MOST_UNTOLD: u64 = 256 << 20;
/// How long one file may take, however it comes.
const EACH_WITHIN: Duration = Duration::from_secs(2 * 60 * 60);
/// The copies whose files are kept, as a program may still be reading those of the last.
const COPIES_KEPT: usize = 2;

/// A file or a folder copied in the session, by its path in the file manager.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CopiedFile {
    path: String,
    directory: bool,
    /// How many bytes the server says a file has; of a folder it says nothing.
    size: Option<u64>,
}

/// The files a server's message says were copied.
pub fn copied(message: &Value) -> Vec<CopiedFile> {
    let files = message.get("files").and_then(Value::as_array);
    let files = files.into_iter().flatten().filter_map(|file| {
        let path = file.get("path").and_then(Value::as_str)?;
        (!last(path).is_empty()).then(|| CopiedFile {
            path: path.to_owned(),
            directory: file.get("directory") == Some(&Value::Bool(true)),
            size: file.get("size_bytes").and_then(Value::as_u64),
        })
    });
    files.take(MOST_COPIED).collect()
}

/// How many bytes copied files have in all, as the server says, without those of folders.
fn size_of(files: &[CopiedFile]) -> u64 {
    files
        .iter()
        .fold(0, |all, file| all.saturating_add(file.size.unwrap_or(0)))
}

/// Copied files as a notice shows them: the first names, and how many and how large they are.
fn about(files: &[CopiedFile]) -> String {
    let names = some_names(files.iter().map(|file| last(&file.path)));
    let size = size_label(size_of(files));
    let size = match files.iter().filter(|file| file.directory).count() {
        0 => Some(size),
        folders if folders == files.len() => None,
        _ => Some(format!("> {size}")),
    };
    let count = (files.len() > 1).then(|| files.len().to_string());
    let much: Vec<String> = count.into_iter().chain(size).collect();
    if much.is_empty() {
        names
    } else {
        format!("{names} ({})", much.join(", "))
    }
}

/// Where the files this program took for the clipboard are, from the first of them on.
type Folder = Arc<Mutex<Option<CopiesFolder>>>;

/// What is to be taken of a copy.
#[derive(Debug)]
pub struct Order {
    files: Vec<CopiedFile>,
    /// What came of it before, and the folder that is in.
    come: Vec<PathBuf>,
    into: Option<PathBuf>,
    /// How many bytes have come since the user asked.
    came: Arc<AtomicU64>,
    under: PathBuf,
    folder: Folder,
}

/// What came of an [`Order`].
#[derive(Debug, Default)]
pub struct Taken {
    /// Where those files are that came, a folder as an archive.
    come: Vec<PathBuf>,
    into: Option<PathBuf>,
    /// Those that did not, and why.
    missing: Vec<CopiedFile>,
    why: Option<String>,
}

/// What the user's answer to a notice asks for.
#[derive(Debug)]
pub enum Asks {
    /// Nothing, as it was a no, or its offer stands no more.
    Nothing,
    /// The files are to be taken.
    Take(Order),
    /// These files, which are here, are to be put on the clipboard.
    Put(Vec<PathBuf>),
}

/// What is to be done once an [`Order`] has ended.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Ended {
    /// The files to put on the clipboard: all that came of the copy, now or before.
    pub put: Vec<PathBuf>,
    /// What to say of those that did not come.
    pub missing: Option<String>,
}

#[derive(Debug, Default)]
enum Stage {
    #[default]
    Idle,
    /// The files are offered, some of which may have come before.
    Offered {
        files: Vec<CopiedFile>,
        come: Vec<PathBuf>,
        into: Option<PathBuf>,
    },
    /// They are on their way.
    Taking {
        about: String,
        /// How many bytes they have in all, where the server said so of each.
        all: Option<u64>,
        came: Arc<AtomicU64>,
        task: Option<AbortHandle>,
    },
    /// They are here, and not on the clipboard, as the user copied something else meanwhile.
    Here(Vec<PathBuf>),
}

/// The files copied in a session, as they are offered and taken.
#[derive(Debug)]
pub struct Copies {
    /// The number of the copy offered or taken last. It goes on from one session to the next, so that
    /// no notice left from the last one names a copy of this.
    last: u64,
    stage: Stage,
    /// What was copied while another copy was on its way.
    next: Option<Vec<CopiedFile>>,
    /// The folder of every client that uses these settings.
    under: PathBuf,
    folder: Folder,
}

impl Copies {
    /// Begins without any, and removes what a client that was cut short left under `under`.
    pub fn new(under: PathBuf) -> Self {
        if under.exists() {
            let old = under.clone();
            std::thread::spawn(move || remove_abandoned(&old));
        }
        Self {
            last: 0,
            stage: Stage::Idle,
            next: None,
            under,
            folder: Folder::default(),
        }
    }

    /// Ends what is under way and forgets what was offered, for the next session.
    pub fn begin(&mut self) {
        self.stop();
        self.next = None;
    }

    fn stop(&mut self) {
        if let Stage::Taking {
            task: Some(task), ..
        } = std::mem::take(&mut self.stage)
        {
            task.abort();
        }
        self.last += 1;
    }

    /// Offers `files` in the place of what was offered before; returns the number of the offer and
    /// what its notice says, or nothing where another copy is on its way, after which they come.
    ///
    /// # Errors
    ///
    /// Where they are too large to be taken, with what to tell the user of it.
    pub fn offer(&mut self, files: Vec<CopiedFile>) -> Result<Option<(u64, String)>, String> {
        if matches!(self.stage, Stage::Taking { .. }) {
            self.next = Some(files);
            return Ok(None);
        }
        self.stop();
        let about = about(&files);
        if size_of(&files) > MOST_COPIED_BYTES {
            return Err(format!("{about} > {}", size_label(MOST_COPIED_BYTES)));
        }
        self.stage = Stage::Offered {
            files,
            come: Vec::new(),
            into: None,
        };
        Ok(Some((self.last, about)))
    }

    /// What was copied while another copy was on its way, once that has ended.
    pub fn next(&mut self) -> Option<Vec<CopiedFile>> {
        let waits = matches!(self.stage, Stage::Taking { .. });
        self.next.take_if(|_| !waits)
    }

    /// Takes in the user's answer to the notice `id`: a yes takes what it offers, a no lets it go, or
    /// ends what is under way.
    pub fn answer(&mut self, id: u64, yes: bool) -> Asks {
        if id != self.last {
            return Asks::Nothing;
        }
        match std::mem::take(&mut self.stage) {
            Stage::Offered { files, come, into } if yes => {
                let came = Arc::new(AtomicU64::new(0));
                let told = files.iter().all(|file| file.size.is_some());
                self.stage = Stage::Taking {
                    about: about(&files),
                    all: told.then(|| size_of(&files)),
                    came: Arc::clone(&came),
                    task: None,
                };
                Asks::Take(Order {
                    files,
                    come,
                    into,
                    came,
                    under: self.under.clone(),
                    folder: Arc::clone(&self.folder),
                })
            }
            Stage::Here(files) if yes => Asks::Put(files),
            // A yes twice.
            taking @ Stage::Taking { .. } if yes => {
                self.stage = taking;
                Asks::Nothing
            }
            stage => {
                self.stage = stage;
                self.stop();
                Asks::Nothing
            }
        }
    }

    /// Keeps the task that takes what was asked for, by which it is ended.
    pub fn begun(&mut self, by: Option<AbortHandle>) {
        if let Stage::Taking { task, .. } = &mut self.stage {
            *task = by;
        }
    }

    /// The number of what is on its way, and what its notice says by now.
    pub fn under_way(&self) -> Option<(u64, String)> {
        let Stage::Taking {
            about, all, came, ..
        } = &self.stage
        else {
            return None;
        };
        let came = size_label(came.load(Ordering::Relaxed));
        let much = match all {
            Some(all) => format!("{came} / {}", size_label(*all)),
            None => came,
        };
        Some((self.last, format!("{about}: {much}")))
    }

    /// Takes in how the taking of `id` ended, and offers again what is missing: with the number of
    /// that offer and what its notice says.
    pub fn done(&mut self, id: u64, taken: Taken) -> (Ended, Option<(u64, String)>) {
        if id != self.last || !matches!(self.stage, Stage::Taking { .. }) {
            return (Ended::default(), None);
        }
        self.stop();
        let ended = Ended {
            put: taken.come.clone(),
            missing: taken.why.map(|why| {
                let names = taken.missing.iter().map(|file| last(&file.path));
                format!("{}: {why}", some_names(names))
            }),
        };
        // A newer copy is offered in its place.
        if taken.missing.is_empty() || self.next.is_some() {
            return (ended, None);
        }
        let about = about(&taken.missing);
        self.stage = Stage::Offered {
            files: taken.missing,
            come: taken.come,
            into: taken.into,
        };
        (ended, Some((self.last, about)))
    }

    /// Offers to put `files`, which are here, on the clipboard, where nothing else is offered.
    pub fn offer_here(&mut self, files: Vec<PathBuf>) -> Option<(u64, String)> {
        if !matches!(self.stage, Stage::Idle) || self.next.is_some() {
            return None;
        }
        let names = files.iter().filter_map(|file| file.file_name()?.to_str());
        let about = some_names(names);
        self.stop();
        self.stage = Stage::Here(files);
        Some((self.last, about))
    }
}

impl Drop for Copies {
    fn drop(&mut self) {
        self.stop();
        *held(&self.folder) = None;
    }
}

fn held(folder: &Mutex<Option<CopiesFolder>>) -> MutexGuard<'_, Option<CopiesFolder>> {
    folder.lock().unwrap_or_else(|e| e.into_inner())
}

/// A folder of this program's own for the files of copies, which goes with it.
///
/// Another client may run beside this one, with its files on the clipboard, so each holds the lock of
/// a file beside its folder for as long as it runs: a folder whose lock is free is nobody's.
#[derive(Debug)]
pub struct CopiesFolder {
    path: PathBuf,
    lock: Option<File>,
}

impl CopiesFolder {
    /// Makes one under `under`.
    fn make(under: &Path) -> io::Result<Self> {
        std::fs::create_dir_all(under)?;
        let path = under.join(format!("{}-{}", stamp(), std::process::id()));
        let lock = File::create_new(lock_of(&path))?;
        lock.lock()?;
        let made = Self {
            path,
            lock: Some(lock),
        };
        make_private(&made.path)?;
        Ok(made)
    }

    /// Makes a folder for one copy, and removes those of older ones.
    fn next(&self) -> io::Result<PathBuf> {
        let mut older: Vec<PathBuf> = std::fs::read_dir(&self.path)?
            .flatten()
            .map(|entry| entry.path())
            .collect();
        older.sort();
        older.truncate((older.len() + 1).saturating_sub(COPIES_KEPT));
        for old in older {
            let _ = std::fs::remove_dir_all(old);
        }
        let path = self.path.join(stamp());
        make_private(&path)?;
        Ok(path)
    }
}

impl Drop for CopiesFolder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
        self.lock = None;
        let _ = std::fs::remove_file(lock_of(&self.path));
    }
}

/// The time, for names that sort by it; no two are the same where the clock has not moved on.
fn stamp() -> String {
    static LAST: Mutex<u128> = Mutex::new(0);
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    *last = now.unwrap_or_default().as_micros().max(*last + 1);
    format!("{last:020}")
}

/// The file that tells whether a folder of copies is still somebody's.
fn lock_of(folder: &Path) -> PathBuf {
    folder.with_extension("lock")
}

/// Whether a name is one a client gives the folder of its copies, a [`stamp`] and its process.
fn is_copies(name: &str) -> bool {
    let digits = |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    let parts = name.split_once('-');
    parts.is_some_and(|(stamp, process)| stamp.len() == 20 && digits(stamp) && digits(process))
}

/// Removes the folders of copies under `under` that no running client holds, and nothing else there:
/// a user who names the program's folder may have something in one that is called the same.
pub(crate) fn remove_abandoned(under: &Path) {
    let entries = std::fs::read_dir(under).into_iter().flatten().flatten();
    for path in entries.map(|entry| entry.path()) {
        let name = path.file_name().and_then(|name| name.to_str());
        if !name.is_some_and(is_copies) {
            continue;
        }
        let lock = lock_of(&path);
        // A link is no folder of a client's, and is not followed.
        if path == lock || !path.symlink_metadata().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        if File::open(&lock).is_ok_and(|lock| lock.try_lock().is_err()) {
            continue;
        }
        let _ = std::fs::remove_dir_all(&path);
        let _ = std::fs::remove_file(lock);
    }
}

/// Makes a folder nobody else reads.
#[cfg(unix)]
fn make_private(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt as _;
    std::fs::DirBuilder::new().mode(0o700).create(path)
}

/// Makes a folder nobody else reads, as every one under the user's own is on Windows.
#[cfg(not(unix))]
fn make_private(path: &Path) -> io::Result<()> {
    std::fs::create_dir(path)
}

/// Takes the files of `order` into a folder of their own, beside what came of the same copy before.
pub async fn take_copied(http: &SelkiesHttpClient, order: Order) -> Taken {
    let Order {
        files,
        mut come,
        into,
        came,
        under,
        folder,
        ..
    } = order;
    let made = blocking(move || {
        if let Some(into) = into.filter(|into| into.is_dir()) {
            return Ok(into);
        }
        let mut own = held(&folder);
        let own = match &mut *own {
            Some(own) => own,
            none => none.insert(CopiesFolder::make(&under)?),
        };
        own.next()
    });
    let into = match made.await {
        Ok(into) => into,
        Err(e) => {
            return Taken {
                come,
                missing: files,
                why: Some(e.to_string()),
                into: None,
            };
        }
    };
    // It may have been removed for newer copies.
    come.retain(|path| path.exists());
    let mut left = MOST_COPIED_BYTES;
    let mut missing = Vec::new();
    let mut why = None;
    let mut files = files.into_iter();
    while let Some(file) = files.next() {
        let (source, name, most) = if file.directory {
            let name = format!("{}.zip", last(&file.path));
            (Source::Folder(&file.path), name, left)
        } else {
            let most = file.size.unwrap_or(MOST_UNTOLD).min(left);
            (Source::File(&file.path), last(&file.path).to_owned(), most)
        };
        let before = came.load(Ordering::Relaxed);
        let one = take_counted(http, source, name, vec![into.clone()], 0, most, &came);
        let one = tokio::time::timeout(EACH_WITHIN, one).await;
        match one.unwrap_or_else(|_| Err(ClientCoreError::Http("took too long".to_owned()))) {
            Ok((path, size)) => {
                left = left.saturating_sub(size);
                come.push(path);
            }
            Err(e) => {
                came.store(before, Ordering::Relaxed);
                // One that was removed meanwhile says nothing about the others.
                let goes_on = matches!(e, ClientCoreError::NotFound(_));
                missing.push(file);
                why = why.filter(|_| goes_on).or_else(|| Some(e.to_string()));
                if !goes_on {
                    missing.extend(files);
                    break;
                }
            }
        }
    }
    Taken {
        come,
        into: Some(into),
        missing,
        why,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn folder(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("selkies-copied-{name}-{}", std::process::id()))
    }

    fn file(path: &str, size: u64) -> CopiedFile {
        CopiedFile {
            path: path.to_owned(),
            directory: false,
            size: Some(size),
        }
    }

    fn names(paths: &[PathBuf]) -> Vec<&str> {
        let names = paths.iter().filter_map(|path| path.file_name()?.to_str());
        names.collect()
    }

    /// Offers files and takes the user's yes; the number of the offer, and what is to be taken.
    fn ordered(copies: &mut Copies, files: Vec<CopiedFile>) -> (u64, Order) {
        let offered = copies.offer(files).expect("not too large");
        let (id, _) = offered.expect("nothing is on its way");
        match copies.answer(id, true) {
            Asks::Take(order) => (id, order),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn an_announcement_of_copied_files_is_read_as_what_it_names() {
        let message = json!({"type": "clipboard_files", "files": [
            {"path": "trip/a.txt", "size_bytes": 5}, {"path": "trip/days", "directory": true},
            {"path": ""}, {"path": "/"}, 7,
        ]});
        let files = copied(&message);
        assert_eq!(about(&files), "a.txt, days (2, > 5 B)");
        assert_eq!(about(&files[..1]), "a.txt (5 B)");
        assert_eq!(about(&files[1..]), "days");
        let long = [file(&format!("trip/{}", "길".repeat(60)), 0)];
        assert_eq!(about(&long), format!("{}… (0 B)", "길".repeat(20)));
        let many: Vec<Value> = (0..200)
            .map(|n| json!({"path": format!("{n}"), "size_bytes": 1_000}))
            .collect();
        let many = copied(&json!({"type": "clipboard_files", "files": many}));
        assert_eq!(about(&many), "0, 1, 2, … (100, 100.0 KB)");
    }

    #[test]
    fn an_answer_takes_the_files_its_own_notice_named_or_none() {
        let under = folder("offers");
        let mut copies = Copies::new(under.clone());
        let offered = |copies: &mut Copies, name: &str| {
            let offered = copies.offer(vec![file(name, 1)]).expect("not too large");
            offered.expect("offered").0
        };
        let first = offered(&mut copies, "a");
        let second = offered(&mut copies, "b");
        assert!(
            matches!(copies.answer(first, true), Asks::Nothing),
            "an old notice"
        );
        let Asks::Take(order) = copies.answer(second, true) else {
            panic!("it stands");
        };
        assert_eq!(order.files, [file("b", 1)]);
        assert!(matches!(copies.answer(second, true), Asks::Nothing), "once");
        assert!(copies.under_way().is_some(), "it goes on");
        copies.begin();

        let refused = offered(&mut copies, "c");
        assert!(matches!(copies.answer(refused, false), Asks::Nothing));
        assert!(
            matches!(copies.answer(refused, true), Asks::Nothing),
            "refused"
        );
        let old = offered(&mut copies, "d");
        copies.begin();
        assert!(
            matches!(copies.answer(old, true), Asks::Nothing),
            "the last session's"
        );

        let large = vec![file("e", 5 << 30), file("f", u64::MAX)];
        let why = copies.offer(large).expect_err("too large");
        assert!(why.ends_with(" > 4.3 GB"), "{why}");
        let why = copies.offer(vec![file("all.iso", 10 << 30)]);
        assert_eq!(why, Err("all.iso (10.7 GB) > 4.3 GB".to_owned()));
        assert!(!under.exists(), "nothing was taken");
    }

    #[tokio::test]
    async fn what_is_on_its_way_is_told_and_can_be_ended() {
        let mut copies = Copies::new(folder("ended"));
        let (_, order) = ordered(
            &mut copies,
            vec![file("a", 3_000_000), file("b", 1_000_000)],
        );
        order.came.store(1_500_000, Ordering::Relaxed);
        let (id, words) = copies.under_way().expect("on its way");
        assert_eq!(words, "a, b (2, 4.0 MB): 1.5 MB / 4.0 MB");
        // One that is copied meanwhile waits, the newest alone.
        for name in ["c", "d"] {
            assert_eq!(copies.offer(vec![file(name, 1)]), Ok(None));
        }
        assert_eq!(copies.next(), None);
        let task = tokio::spawn(std::future::pending::<()>());
        copies.begun(Some(task.abort_handle()));
        assert!(matches!(copies.answer(id, false), Asks::Nothing));
        assert!(task.await.expect_err("ended").is_cancelled());
        assert_eq!(copies.under_way(), None);
        assert_eq!(copies.next(), Some(vec![file("d", 1)]));
        // What it says once it has ended is not heard.
        let late = Taken {
            come: vec![PathBuf::from("a")],
            ..Taken::default()
        };
        assert_eq!(copies.done(id, late), (Ended::default(), None));

        // The end of the session ends it too, and forgets what waited.
        let _ordered = ordered(&mut copies, vec![file("a", 1)]);
        let task = tokio::spawn(std::future::pending::<()>());
        copies.begun(Some(task.abort_handle()));
        assert_eq!(copies.offer(vec![file("b", 1)]), Ok(None));
        copies.begin();
        assert!(task.await.expect_err("ended").is_cancelled());
        assert_eq!(copies.next(), None);
    }

    /// A client of a server that gives each of `answers` to one request, and the routes it was asked
    /// for.
    async fn served(
        answers: Vec<&'static str>,
    ) -> (SelkiesHttpClient, tokio::task::JoinHandle<Vec<String>>) {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await;
        let listener = listener.expect("a port");
        let address = listener.local_addr().expect("an address");
        let server = tokio::spawn(async move {
            let mut asked = Vec::new();
            for answer in answers {
                let (mut stream, _) = listener.accept().await.expect("a client");
                let mut request = vec![0; 4096];
                let read = stream.read(&mut request).await.expect("a request");
                stream.write_all(answer.as_bytes()).await.expect("answered");
                let request = String::from_utf8_lossy(&request[..read]).into_owned();
                asked.push(request.split(' ').nth(1).unwrap_or_default().to_owned());
            }
            asked
        });
        let config = selkies_client_core::ClientConfig::new(format!("http://{address}"));
        (SelkiesHttpClient::new(&config).expect("a client"), server)
    }

    const HI: &str = "HTTP/1.1 200 OK\r\nconnection: close\r\ncontent-length: 2\r\n\r\nhi";
    const GONE: &str = "HTTP/1.1 404 Not Found\r\nconnection: close\r\ncontent-length: 0\r\n\r\n";
    const CUT: &str = "HTTP/1.1 200 OK\r\nconnection: close\r\ncontent-length: 9\r\n\r\nhi";

    #[tokio::test]
    async fn copied_files_are_taken_under_their_own_names_and_go_with_the_program() {
        let (http, server) = served(vec![HI, HI]).await;
        let under = folder("files");
        let mut copies = Copies::new(under.clone());
        let days = CopiedFile {
            directory: true,
            size: None,
            ..file("trip/days", 0)
        };
        let (id, order) = ordered(&mut copies, vec![file("trip/a.txt", 2), days]);
        let taken = take_copied(&http, order).await;
        assert_eq!(
            copies.under_way().expect("still").1,
            "a.txt, days (2, > 2 B): 4 B"
        );
        let (ended, again) = copies.done(id, taken);
        assert_eq!((ended.missing, again), (None, None));
        assert_eq!(names(&ended.put), ["a.txt", "days.zip"]);
        assert_eq!(std::fs::read(&ended.put[0]).expect("read"), b"hi");
        let asked = server.await.expect("asked");
        let routes = [
            "/api/files/trip/a.txt",
            "/api/file-manager/zip?path=trip%2Fdays",
        ];
        assert_eq!(asked, routes);

        // Not put, as something else was copied meanwhile, they are offered.
        let (id, about) = copies.offer_here(ended.put.clone()).expect("offered");
        assert_eq!(about, "a.txt, days.zip");
        assert!(matches!(copies.answer(id, true), Asks::Put(files) if files == ended.put));
        drop(copies);
        let left = std::fs::read_dir(&under).expect("there").count();
        assert_eq!(left, 0);
        std::fs::remove_dir_all(&under).expect("removed");
    }

    #[tokio::test]
    async fn only_what_did_not_come_is_taken_again() {
        let (http, server) = served(vec![HI, GONE, HI, CUT, HI, HI, HI]).await;
        let under = folder("missing");
        let mut copies = Copies::new(under.clone());
        let files = ["a", "b", "c", "d", "e"].map(|name| file(name, 2));
        let (id, order) = ordered(&mut copies, files.to_vec());
        let taken = take_copied(&http, order).await;
        let (ended, again) = copies.done(id, taken);
        assert_eq!(names(&ended.put), ["a", "c"]);
        let missing = ended.missing.expect("some are missing");
        assert!(missing.starts_with("b, d, e: "), "{missing}");
        // What was cut short left nothing.
        let folder = ended.put[0].parent().expect("a folder").to_owned();
        let there = std::fs::read_dir(&folder).expect("there").flatten();
        let unfinished = there.map(|entry| entry.file_name());
        let mut unfinished = unfinished.filter(|name| name.to_string_lossy().ends_with(".part"));
        assert_eq!(unfinished.next(), None);

        let (id, about) = again.expect("offered again");
        assert_eq!(about, "b, d, e (3, 6 B)");
        let Asks::Take(order) = copies.answer(id, true) else {
            panic!("it stands");
        };
        let taken = take_copied(&http, order).await;
        let (ended, again) = copies.done(id, taken);
        assert_eq!(
            names(&ended.put),
            ["a", "c", "b", "d", "e"],
            "all of the copy"
        );
        assert!(ended.put.iter().all(|path| path.parent() == Some(&folder)));
        assert_eq!((ended.missing, again), (None, None));
        let asked = server.await.expect("asked");
        let asked: Vec<_> = asked.iter().map(|route| &route[11..]).collect();
        assert_eq!(asked, ["a", "b", "c", "d", "b", "d", "e"]);
        drop(copies);
        std::fs::remove_dir_all(&under).expect("removed");
    }

    #[tokio::test]
    async fn a_file_is_no_larger_than_it_was_announced() {
        let (http, _) = served(vec![HI]).await;
        let under = folder("larger");
        let mut copies = Copies::new(under.clone());
        let (id, order) = ordered(&mut copies, vec![file("a", 1)]);
        let taken = take_copied(&http, order).await;
        let (ended, _) = copies.done(id, taken);
        assert_eq!(ended.put, Vec::<PathBuf>::new());
        assert!(
            ended
                .missing
                .expect("missing")
                .contains("more than the 1 bytes")
        );
        drop(copies);
        std::fs::remove_dir_all(&under).expect("removed");
    }

    #[test]
    fn each_copy_gets_a_folder_of_its_own_and_the_old_ones_go() {
        let under = folder("copied");
        let own = CopiesFolder::make(&under).expect("made");
        let first = own.next().expect("made");
        std::fs::write(first.join("a.txt"), b"a").expect("written");
        let second = own.next().expect("made");
        assert!(first.exists() && second.exists());
        let third = own.next().expect("made");
        assert!(!first.exists() && second.exists() && third.exists());
        #[cfg(unix)]
        for folder in [&own.path, &third] {
            use std::os::unix::fs::PermissionsExt as _;
            let kind = std::fs::metadata(folder).expect("there");
            assert_eq!(kind.permissions().mode() & 0o777, 0o700);
        }
        std::fs::remove_dir_all(&under).expect("removed");
    }

    #[test]
    fn what_a_client_that_was_cut_short_left_goes_and_a_running_ones_stays() {
        let under = folder("abandoned");
        let running = CopiesFolder::make(&under).expect("made");
        let mut cut_short = CopiesFolder::make(&under).expect("made");
        std::fs::write(cut_short.path.join("a.txt"), b"a").expect("written");
        cut_short.lock = None;
        let nobodys = under.join("00000000000000000001-7");
        std::fs::create_dir(&nobodys).expect("made");
        let users = ["1-2", "00000000000000000001", "holiday-2026"].map(|name| under.join(name));
        for folder in &users {
            std::fs::create_dir(folder).expect("made");
        }
        remove_abandoned(&under);
        assert!(running.path.exists() && lock_of(&running.path).exists());
        assert!(!cut_short.path.exists() && !lock_of(&cut_short.path).exists());
        assert!(!nobodys.exists());
        drop((running, cut_short));
        assert!(users.iter().all(|folder| folder.is_dir()));
        assert_eq!(std::fs::read_dir(&under).expect("there").count(), 3);
        std::fs::remove_dir_all(&under).expect("removed");
    }
}
