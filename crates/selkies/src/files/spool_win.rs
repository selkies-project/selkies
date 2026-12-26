/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The print spool on Windows: a printer writes documents into it, and each is announced once it is
//! whole.
//!
//! The directory is looked at every half second rather than watched: a document that is whole is told
//! by two looks that find it the same and by an open that lets nobody else write, which fails while
//! the program that prints still has it open. Notifications tell neither, and leave out what comes
//! faster than they are read.
//!
//! The printer `selkies printer install` makes writes every document into one file
//! ([`winspool::PORT_FILE`]), so [`PrintQueue`] gives each a name of its own before the next takes its
//! place. The file is marked as one to read only as soon as it is there: the spooler goes on writing
//! what it has open, and cannot open the file for another document until the first has its name.
//! What it cannot open it tries again every few seconds, so the next document waits in the queue.

use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

use windows::Win32::Foundation::{ERROR_SHARING_VIOLATION, HANDLE};
use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_READONLY, FILE_FLAGS_AND_ATTRIBUTES,
    FILE_NOTIFY_CHANGE_FILE_NAME, FILE_SHARE_READ, FindCloseChangeNotification,
    FindFirstChangeNotificationW, FindNextChangeNotification, SetFileAttributesW,
};
use windows::Win32::System::Threading::WaitForSingleObject;
use windows::core::HSTRING;

use super::confine::{FileRoot, realpath};
use super::printing::{OnDocument, SETTLE_SECONDS, pending};
use super::winspool;

/// How often a document that is being printed is tried to be named.
const PRINTING: Duration = Duration::from_millis(20);
/// How long nothing is printed before the server is asked whether it ends.
const IDLE: Duration = Duration::from_millis(500);
/// The longest name a title gives a document, in characters.
const LONGEST_NAME: usize = 120;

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

/// What tells that a file came into a folder or left it, closed as it goes.
struct Changes(HANDLE);

impl Changes {
    fn of(folder: &Path) -> io::Result<Self> {
        // SAFETY: the name outlives the call.
        let changes = unsafe {
            FindFirstChangeNotificationW(
                &HSTRING::from(folder),
                false,
                FILE_NOTIFY_CHANGE_FILE_NAME,
            )
        };
        Ok(Self(changes?))
    }

    /// Until something changed, or for [`IDLE`].
    fn wait(&self) {
        // SAFETY: the handle is this value's own.
        unsafe {
            WaitForSingleObject(self.0, IDLE.as_millis() as u32);
            // Nothing is lost where this fails: the next wait ends at once.
            let _ = FindNextChangeNotification(self.0);
        }
    }
}

impl Drop for Changes {
    fn drop(&mut self) {
        // SAFETY: the handle is this value's own.
        let _ = unsafe { FindCloseChangeNotification(self.0) };
    }
}

/// A name no document of `spool` has, after what the program that printed calls the document.
fn free_name(spool: &Path, title: Option<&str>) -> PathBuf {
    let plain: String = title
        .unwrap_or_default()
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    let tidy = |text: &str| -> String {
        let text = text.trim_start_matches(['.', '_', ' ']);
        text.trim_end_matches(['.', ' ']).to_string()
    };
    let mut name: String = tidy(&plain).chars().take(LONGEST_NAME).collect();
    if name.to_lowercase().ends_with(".pdf") {
        name.truncate(name.len() - ".pdf".len());
    }
    name = tidy(&name);
    // One of a device, as `con`, is no file's.
    let root = FileRoot::new(realpath(spool));
    if name.is_empty() || root.resolve_name(&format!("{name}.pdf")).is_none() {
        name = "document".to_string();
    }
    (1..)
        .map(|number| match number {
            1 => spool.join(format!("{name}.pdf")),
            _ => spool.join(format!("{name} ({number}).pdf")),
        })
        .find(|path| !path.exists())
        .expect("a number no document has")
}

fn mark(path: &Path, as_one: FILE_FLAGS_AND_ATTRIBUTES) -> io::Result<()> {
    // SAFETY: the name outlives the call.
    unsafe { SetFileAttributesW(&HSTRING::from(path), as_one) }?;
    Ok(())
}

/// Give the document the printer writes into `spool` a name of its own, as soon as it is written;
/// whether there was one. `title` asks the spooler what the document is called.
#[expect(
    clippy::disallowed_methods,
    reason = "the printer's own file in the operator's print spool"
)]
fn take(spool: &Path, title: impl Fn() -> Option<String>, stop: &AtomicBool) -> bool {
    let port = spool.join(winspool::PORT_FILE);
    if mark(&port, FILE_ATTRIBUTE_READONLY).is_err() && !port.exists() {
        return false;
    }
    let (mut called, mut asked, mut warned) = (None, 0, false);
    while !stop.load(Ordering::Relaxed) {
        // The spooler may not say so at the first moment, and never does of a file left behind.
        if called.is_none() && asked < 10 {
            called = title();
            asked += 1;
        }
        let path = free_name(spool, called.as_deref());
        let error = match std::fs::rename(&port, &path) {
            Ok(()) => {
                let _ = mark(&path, FILE_ATTRIBUTE_NORMAL);
                // Of a document that was given up before anything of it was written.
                if std::fs::metadata(&path).is_ok_and(|file| file.len() == 0) && unwritten(&path) {
                    let _ = std::fs::remove_file(&path);
                }
                return true;
            }
            Err(error) => error,
        };
        if error.kind() == io::ErrorKind::NotFound {
            return false;
        }
        // The spooler has it open for as long as it prints.
        if error.raw_os_error() == Some(ERROR_SHARING_VIOLATION.0 as i32) {
            std::thread::sleep(PRINTING);
            continue;
        }
        if !warned {
            log::warn!(target: "printing", "A printed document cannot be handed over: {error}");
            warned = true;
        }
        std::thread::sleep(IDLE);
    }
    false
}

/// Take what the printer writes into `spool` until `stop`.
fn take_all(spool: &Path, stop: &AtomicBool) {
    let port = winspool::port_name(spool);
    let queue = winspool::printers().map(|printers| {
        printers
            .into_iter()
            .find(|queue| winspool::same_port(&queue.port, &port))
    });
    match queue {
        Ok(Some(queue)) => {
            log::info!(target: "printing", "What is printed to \"{}\" goes to the page", queue.name);
        }
        Ok(None) => log::info!(
            target: "printing",
            "No printer writes into {}; `selkies printer install`, as administrator, makes one for the folder the server has by default",
            spool.display()
        ),
        Err(error) => {
            log::info!(target: "printing", "No printer: Windows' print spooler does not answer ({error})");
        }
    }
    let changes = Changes::of(spool);
    while !stop.load(Ordering::Relaxed) {
        if take(spool, || winspool::title_at(&port), stop) {
            continue;
        }
        match &changes {
            Ok(changes) => changes.wait(),
            Err(_) => std::thread::sleep(PRINTING),
        }
    }
}

/// Names the documents of the printer that writes into the spool, whether it is there yet or not.
pub struct PrintQueue {
    spool: PathBuf,
    stop: Arc<AtomicBool>,
}

impl PrintQueue {
    /// For the printer that writes into `spool`.
    pub fn new(spool: PathBuf) -> Self {
        PrintQueue {
            spool,
            stop: Arc::default(),
        }
    }

    /// The configured name, which the printer has not from here: an administrator makes it.
    pub fn with_name(self, _configured: &str) -> Self {
        self
    }

    /// Start to take documents, on a thread of its own, since the spooler may keep it waiting.
    pub async fn start(&mut self) -> bool {
        let (spool, stop) = (self.spool.clone(), self.stop.clone());
        let thread = std::thread::Builder::new().name("printer".into());
        thread.spawn(move || take_all(&spool, &stop)).is_ok()
    }

    /// Take no more.
    pub async fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl Drop for PrintQueue {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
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

    /// Open the printer's file as the spooler does for a document.
    fn print(spool: &Path) -> io::Result<std::fs::File> {
        let mut open = OpenOptions::new();
        open.write(true).create(true).truncate(true);
        open.share_mode(FILE_SHARE_READ.0)
            .open(spool.join(winspool::PORT_FILE))
    }

    #[test]
    fn the_next_document_waits_until_the_one_before_has_its_name() {
        use std::io::Write;
        let spool = tempfile::tempdir().unwrap();
        let spool = spool.path();
        let stop = AtomicBool::new(false);
        let title = || Some("Report: May.pdf".to_string());
        assert!(!take(spool, title, &stop), "nothing is printed");

        let mut first = print(spool).unwrap();
        std::thread::scope(|scope| {
            let taken = scope.spawn(|| take(spool, title, &stop));
            // Until it is marked, which is when nobody else gets at it any more.
            let port = spool.join(winspool::PORT_FILE);
            while !port.metadata().unwrap().permissions().readonly() {
                std::thread::sleep(Duration::from_millis(1));
            }
            first.write_all(b"%PDF one").unwrap();
            drop(first);
            // As the spooler, which tries again. Never does it get the file the first is in.
            let mut second = loop {
                match print(spool) {
                    Ok(file) => break file,
                    Err(_) => std::thread::sleep(Duration::from_millis(1)),
                }
            };
            assert_eq!(
                std::fs::read(spool.join("Report_ May.pdf")).unwrap(),
                b"%PDF one"
            );
            second.write_all(b"%PDF two").unwrap();
            assert!(taken.join().unwrap());
        });
        assert!(take(spool, title, &stop));
        let second = spool.join("Report_ May (2).pdf");
        assert_eq!(std::fs::read(&second).unwrap(), b"%PDF two");
        std::fs::remove_file(&second).expect("nothing keeps it from being removed");
        assert_eq!(pending(spool), [("Report_ May.pdf".to_string(), 8)]);
    }

    #[test]
    fn a_document_given_up_leaves_nothing() {
        let spool = tempfile::tempdir().unwrap();
        drop(print(spool.path()).unwrap());
        assert!(take(spool.path(), || None, &AtomicBool::new(false)));
        assert_eq!(std::fs::read_dir(spool.path()).unwrap().count(), 0);
    }

    #[test]
    fn a_title_becomes_a_name_the_page_can_ask_for() {
        let spool = tempfile::tempdir().unwrap();
        let named = |title: &str| {
            let path = free_name(spool.path(), Some(title));
            let name = path.file_name().unwrap().to_str().unwrap().to_string();
            assert_eq!(super::super::printing::document_name(&name), Some(&*name));
            name
        };
        for (title, name) in [
            ("Untitled - Notepad", "Untitled - Notepad.pdf"),
            ("https://example.org/a?b", "https___example.org_a_b.pdf"),
            (r"C:\tmp\Brief.docx", "C__tmp_Brief.docx.pdf"),
            ("Rechnung für März.PDF", "Rechnung für März.pdf"),
            ("..", "document.pdf"),
            ("", "document.pdf"),
            ("con", "document.pdf"),
            ("a\nb. ", "a_b.pdf"),
        ] {
            assert_eq!(named(title), name, "{title:?}");
        }
        assert_eq!(named(&"ü".repeat(500)).chars().count(), LONGEST_NAME + 4);
    }

    #[test]
    fn a_queue_takes_what_is_printed_while_it_runs() {
        let spool = tempfile::tempdir().unwrap();
        // One left by a printer that printed while no server ran.
        std::fs::write(spool.path().join(winspool::PORT_FILE), b"%PDF").unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let mut queue = PrintQueue::new(spool.path().to_path_buf());
        assert!(runtime.block_on(queue.start()));
        let wait = |count: usize| {
            for _ in 0..500 {
                if pending(spool.path()).len() == count {
                    return;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            panic!("{:?}", pending(spool.path()));
        };
        wait(1);
        std::fs::write(spool.path().join(winspool::PORT_FILE), b"%PDF").unwrap();
        wait(2);
        runtime.block_on(queue.stop());
    }
}
