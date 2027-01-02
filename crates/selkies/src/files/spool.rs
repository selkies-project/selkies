/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The print spool's two ends on Linux: the inotify watcher that announces what lands in it, and the
//! CUPS scheduler whose backend writes there ([`super::printing`]).

use std::collections::HashMap;
use std::ffi::{CString, OsStr};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use nix::unistd::AccessFlags;

use super::printing::{
    DEFAULT_QUEUE_INFO, DEFAULT_QUEUE_NAME, OnDocument, SETTLE_SECONDS, default_paper,
    pdf_passthrough, queue_names,
};

/// The queue's PPD, as shipped (A4).
pub(super) const PPD: &str = include_str!("../../assets/cups/selkies.ppd");
/// The queue's CUPS backend, written into the scheduler's private tree.
const BACKEND: &[u8] = include_bytes!("../../assets/cups/backend");

/// Announces each document that lands whole in the spool (the [`super::printing`] docs).
pub struct SpoolWatcher {
    stop: Arc<AtomicBool>,
    reader: Option<std::thread::JoinHandle<()>>,
    task: tokio::task::JoinHandle<()>,
}

/// The inotify events the watcher reads: a name created, moved in, opened, modified, or
/// closed after writing.
const WATCH_MASK: u32 =
    libc::IN_CREATE | libc::IN_MOVED_TO | libc::IN_OPEN | libc::IN_MODIFY | libc::IN_CLOSE_WRITE;

impl SpoolWatcher {
    /// Watch `spool`, creating it where missing, and call `on_document` for each whole file
    /// whose name `accepts` takes; fails where inotify cannot watch the directory.
    #[expect(
        clippy::disallowed_methods,
        reason = "the print spool the settings name"
    )]
    pub fn start(
        spool: PathBuf,
        accepts: fn(&str) -> bool,
        on_document: OnDocument,
    ) -> std::io::Result<SpoolWatcher> {
        std::fs::create_dir_all(&spool)?;
        let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let c_spool = CString::new(spool.as_os_str().as_bytes()).map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "spool path holds a NUL")
        })?;
        if unsafe { libc::inotify_add_watch(fd, c_spool.as_ptr(), WATCH_MASK) } < 0 {
            let e = std::io::Error::last_os_error();
            unsafe { libc::close(fd) };
            return Err(e);
        }
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<(u32, String)>();
        let reader = {
            let stop = stop.clone();
            std::thread::Builder::new()
                .name("selkies-spool".into())
                .spawn(move || read_events(fd, &stop, &tx))?
        };
        let task = tokio::spawn(announce_loop(rx, spool, accepts, on_document));
        Ok(SpoolWatcher {
            stop,
            reader: Some(reader),
            task,
        })
    }

    /// Stop watching; the reader thread ends within its poll interval.
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.task.abort();
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

impl Drop for SpoolWatcher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.task.abort();
    }
}

/// The reader thread: poll the inotify descriptor, parse each event into its mask and name,
/// and send them on; closes the descriptor when told to stop or when the receiver is gone.
fn read_events(fd: i32, stop: &AtomicBool, tx: &tokio::sync::mpsc::UnboundedSender<(u32, String)>) {
    let mut buf = vec![0u8; 64 * 1024];
    while !stop.load(Ordering::Relaxed) {
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let ready = unsafe { libc::poll(&mut pfd, 1, 200) };
        if ready <= 0 {
            continue;
        }
        let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
        if n <= 0 {
            continue;
        }
        let mut offset = 0usize;
        let header = std::mem::size_of::<libc::inotify_event>();
        while offset + header <= n as usize {
            let event: libc::inotify_event =
                unsafe { std::ptr::read_unaligned(buf.as_ptr().add(offset).cast()) };
            let name_start = offset + header;
            let name_end = (name_start + event.len as usize).min(n as usize);
            let name_bytes = &buf[name_start..name_end];
            let name = name_bytes
                .iter()
                .position(|b| *b == 0)
                .map_or(name_bytes, |nul| &name_bytes[..nul]);
            let name = String::from_utf8_lossy(name).into_owned();
            if !name.is_empty() && tx.send((event.mask, name)).is_err() {
                unsafe { libc::close(fd) };
                return;
            }
            offset = name_end;
        }
    }
    unsafe { libc::close(fd) };
}

/// The announcing task: a document moved in or closed after writing is announced at once; one
/// merely created is announced after [`SETTLE_SECONDS`] unless it is opened or modified first.
async fn announce_loop(
    mut rx: tokio::sync::mpsc::UnboundedReceiver<(u32, String)>,
    spool: PathBuf,
    accepts: fn(&str) -> bool,
    on_document: OnDocument,
) {
    let mut settling: HashMap<String, tokio::task::AbortHandle> = HashMap::new();
    while let Some((mask, name)) = rx.recv().await {
        if mask & libc::IN_ISDIR != 0 || !accepts(&name) {
            continue;
        }
        if let Some(timer) = settling.remove(&name) {
            timer.abort();
        }
        if mask & (libc::IN_MOVED_TO | libc::IN_CLOSE_WRITE) != 0 {
            announce(&spool, &name, &on_document);
        } else if mask & libc::IN_CREATE != 0 {
            let (spool, on_document, settled_name) =
                (spool.clone(), on_document.clone(), name.clone());
            let timer = tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs_f64(SETTLE_SECONDS)).await;
                announce(&spool, &settled_name, &on_document);
            });
            settling.insert(name, timer.abort_handle());
        }
    }
}

/// Announce `name` where it is still in the spool.
fn announce(spool: &Path, name: &str, on_document: &OnDocument) {
    let Ok(meta) = std::fs::metadata(spool.join(name)) else {
        return;
    };
    on_document(name, meta.len());
}

/// The first `name` in an absolute directory of the `:`-separated `path` the caller may
/// `access` with `mode`: a file, never a directory ([`crate::core::find_on_search_path`]).
fn which_in(path: &str, name: &str, mode: AccessFlags) -> Option<PathBuf> {
    crate::core::find_on_search_path(OsStr::new(path), name, |candidate, metadata| {
        metadata.is_file() && nix::unistd::access(candidate, mode).is_ok()
    })
}

/// Escape a directive value for CUPS `printers.conf` (matching `cupsFilePutConf`: `cupsFileGetConf`
/// treats unescaped `#` as an inline comment to end of line and strips only a `\` immediately
/// before `#`, leaving `\\` and `\n` literal).
pub(super) fn escape_cups_conf_value(value: &str) -> String {
    value.replace('#', "\\#")
}

/// The session's print queue (the [`super::printing`] docs).
pub struct PrintQueue {
    /// The scheduler's state root.
    pub root: PathBuf,
    /// The socket applications print to.
    pub socket: PathBuf,
    /// Where the backend writes finished jobs.
    pub spool: PathBuf,
    /// The CUPS queue identifier (sanitized; no spaces or path separators).
    pub name: String,
    /// The CUPS `Info` description shown in print dialogs.
    pub info: String,
    /// The paper the queue defaults to.
    pub paper: String,
    process: Option<tokio::process::Child>,
}

#[expect(
    clippy::disallowed_methods,
    reason = "the scheduler's own tree under the runtime directory, and the scheduler it runs"
)]
impl PrintQueue {
    /// Where the scheduler is looked for, beyond `PATH`: the sbin directories a session's
    /// `PATH` usually leaves out.
    pub const SEARCH_PATH: &'static str = ":/usr/sbin:/usr/local/sbin";

    /// A queue spooling to `spool`, its state under `$XDG_RUNTIME_DIR/selkies-cups`, or
    /// `selkies-cups-<uid>` in the temporary directory without a runtime directory.
    pub fn new(spool: PathBuf) -> Self {
        let runtime = std::env::var("XDG_RUNTIME_DIR")
            .ok()
            .filter(|r| !r.is_empty());
        Self::with_root(
            spool,
            Self::state_root(runtime.as_deref(), &std::env::temp_dir()),
        )
    }

    /// The state root for a runtime directory, or for the temporary directory without one.
    pub fn state_root(runtime_dir: Option<&str>, temp_dir: &Path) -> PathBuf {
        match runtime_dir {
            Some(runtime) => Path::new(runtime).join("selkies-cups"),
            None => temp_dir.join(format!("selkies-cups-{}", nix::unistd::getuid().as_raw())),
        }
    }

    /// A queue with its state under `root`.
    pub fn with_root(spool: PathBuf, root: PathBuf) -> Self {
        PrintQueue {
            socket: root.join("cups.sock"),
            root,
            spool,
            name: DEFAULT_QUEUE_NAME.into(),
            info: DEFAULT_QUEUE_INFO.into(),
            paper: "A4".into(),
            process: None,
        }
    }

    /// Set the queue's CUPS name and `Info` description from `configured` ([`queue_names`]).
    pub fn with_name(mut self, configured: &str) -> Self {
        let (name, info) = queue_names(configured);
        self.name = name;
        self.info = info;
        self
    }

    /// `(cupsd, server bin, data dir)` of the release bundle's CUPS, else of the installed
    /// one, or `None`.
    pub fn programs() -> Option<(PathBuf, PathBuf, PathBuf)> {
        let bundled = crate::commands::bundle::Bundle::locate()
            .map(|b| format!("{}:", b.libexec().join("cups/sbin").display()))
            .unwrap_or_default();
        Self::programs_on(&format!(
            "{bundled}{}{}",
            std::env::var("PATH").unwrap_or_default(),
            Self::SEARCH_PATH
        ))
    }

    /// Whether the scheduler at `cupsd` runs where it is: the one under `bundle`, the release
    /// bundle's `libexec`. No distribution confines that path, and the program finds the
    /// libraries the bundle carries only relative to where it stands.
    fn runs_in_place(cupsd: &Path, bundle: Option<&Path>) -> bool {
        bundle.is_some_and(|libexec| cupsd.starts_with(libexec))
    }

    /// [`PrintQueue::programs`] over an explicit search path.
    pub fn programs_on(path: &str) -> Option<(PathBuf, PathBuf, PathBuf)> {
        let cupsd = which_in(path, "cupsd", AccessFlags::X_OK)?;
        let prefix = std::fs::canonicalize(&cupsd)
            .ok()?
            .parent()?
            .parent()?
            .to_path_buf();
        for lib in ["lib", "lib64", "libexec"] {
            let server_bin = prefix.join(lib).join("cups");
            if server_bin.join("daemon/cups-exec").is_file() && server_bin.join("filter").is_dir() {
                return Some((cupsd, server_bin, prefix.join("share/cups")));
            }
        }
        None
    }

    /// `(path, mode)` of a `cupsd` on the search path that this user can neither read nor
    /// run, which [`PrintQueue::programs`] passes over, or `None`. The queue runs a copy of the
    /// program as the session user, so a scheduler installed for root alone cannot serve it
    /// however it is configured.
    pub fn locked_scheduler() -> Option<(PathBuf, u32)> {
        Self::locked_scheduler_on(&format!(
            "{}{}",
            std::env::var("PATH").unwrap_or_default(),
            Self::SEARCH_PATH
        ))
    }

    /// [`PrintQueue::locked_scheduler`] over an explicit search path.
    pub fn locked_scheduler_on(path: &str) -> Option<(PathBuf, u32)> {
        let cupsd = which_in(path, "cupsd", AccessFlags::F_OK)?;
        if nix::unistd::access(&cupsd, AccessFlags::R_OK | AccessFlags::X_OK).is_ok() {
            return None;
        }
        let mode = std::fs::metadata(&cupsd).ok()?.permissions().mode() & 0o7777;
        Some((cupsd, mode))
    }

    /// Make the state root this user's alone, or refuse it: without a runtime directory it
    /// sits in the shared temporary one under a predictable name, where another account could
    /// create it first and plant the programs and configuration the scheduler then runs as
    /// this user.
    pub fn claim_root(&self) -> std::io::Result<()> {
        match nix::unistd::mkdir(&self.root, nix::sys::stat::Mode::from_bits_truncate(0o700)) {
            Ok(()) | Err(nix::errno::Errno::EEXIST) => {}
            Err(e) => return Err(e.into()),
        }
        let st = std::fs::symlink_metadata(&self.root)?;
        if !st.is_dir() || st.uid() != nix::unistd::getuid().as_raw() || st.mode() & 0o022 != 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!(
                    "{} is not a directory this user alone owns and writes",
                    self.root.display()
                ),
            ));
        }
        Ok(())
    }

    /// Lay the scheduler's tree out under the root: its directories, the links to the
    /// installed filters and daemons, the backend, the PPD on the requested paper, and the
    /// configuration naming them.
    fn prepare(&mut self, server_bin: &Path, data_dir: &Path) -> std::io::Result<()> {
        self.claim_root()?;
        for sub in ["ppd", "state", "cache", "spool", "tmp", "bin/backend"] {
            std::fs::create_dir_all(self.root.join(sub))?;
        }
        std::fs::create_dir_all(&self.spool)?;
        for sub in ["filter", "daemon"] {
            let link = self.root.join("bin").join(sub);
            if std::fs::symlink_metadata(&link)
                .map(|m| m.file_type().is_symlink())
                .unwrap_or(false)
            {
                std::fs::remove_file(&link)?;
            }
            std::os::unix::fs::symlink(server_bin.join(sub), &link)?;
        }
        let backend = self.root.join("bin/backend/selkies");
        std::fs::write(&backend, BACKEND)?;
        std::fs::set_permissions(&backend, std::fs::Permissions::from_mode(0o755))?;
        let requested = std::env::var("PAPERSIZE").unwrap_or_default();
        let (ppd, size) = default_paper(PPD, &requested);
        let ppd = if server_bin.join("filter/pdftopdf").exists() {
            ppd
        } else {
            pdf_passthrough(&ppd)
        };
        if !requested.is_empty() && size.is_none() {
            log::warn!(target: "printing", "PAPERSIZE={requested} names no size the {} queue offers; it stays on A4", self.name);
        }
        self.paper = size.unwrap_or_else(|| "A4".into());
        let ppd_dir = self.root.join("ppd");
        let ppd_meta = std::fs::symlink_metadata(&ppd_dir)?;
        if !ppd_meta.is_dir() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("{} is not a real directory", ppd_dir.display()),
            ));
        }
        if let Ok(entries) = std::fs::read_dir(&ppd_dir) {
            for entry in entries.flatten() {
                if entry.path().extension().is_some_and(|ext| ext == "ppd")
                    && entry.file_type().is_ok_and(|t| !t.is_dir())
                {
                    let _ = std::fs::remove_file(entry.path());
                }
            }
        }
        let staged_ppd = ppd_dir.join(format!(".{}.ppd.new", self.name));
        let target_ppd = ppd_dir.join(format!("{}.ppd", self.name));
        std::fs::write(&staged_ppd, ppd)?;
        std::fs::rename(&staged_ppd, &target_ppd)?;
        let root = self.root.display();
        let files_conf = format!(
            "ServerRoot {root}\nServerBin {root}/bin\nDataDir {}\nStateDir {root}/state\nCacheDir {root}/cache\nRequestRoot {root}/spool\nTempDir {root}/tmp\nLogFileGroup {}\nAccessLog {root}/access.log\nPageLog {root}/page.log\nErrorLog {root}/error.log\nPrintcap {root}/printcap\n",
            data_dir.display(),
            nix::unistd::getgid().as_raw()
        );
        let cupsd_conf = format!(
            "Listen {}\nLogLevel warn\nBrowsing Off\nWebInterface No\n",
            self.socket.display()
        );
        let printers_conf = format!(
            "<DefaultPrinter {}>\nInfo {}\nLocation In the browser\nDeviceURI selkies:{}\nState Idle\nAccepting Yes\nShared No\nJobSheets none none\nErrorPolicy retry-job\n</DefaultPrinter>\n",
            self.name,
            escape_cups_conf_value(&self.info),
            self.spool.display()
        );
        std::fs::write(self.root.join("cups-files.conf"), files_conf)?;
        std::fs::write(self.root.join("cupsd.conf"), cupsd_conf)?;
        std::fs::write(self.root.join("printers.conf"), printers_conf)?;
        if self.socket.exists() {
            std::fs::remove_file(&self.socket)?;
        }
        Ok(())
    }

    /// Start the scheduler; `false` where CUPS is not installed or the queue did not come up.
    ///
    /// A host's scheduler runs as a copy of the program: a distribution confines the system
    /// scheduler, by its path, to the system's directories and backends, which a queue under
    /// the runtime directory has neither of. The copy is renamed into place, which a scheduler
    /// still running the old copy (left by a server that died without stopping it) never
    /// blocks the way writing over its program would. The bundle's runs in place
    /// ([`PrintQueue::runs_in_place`]).
    pub async fn start(&mut self) -> bool {
        let Some((cupsd, server_bin, data_dir)) = Self::programs() else {
            match Self::locked_scheduler() {
                Some((path, mode)) => log::warn!(
                    target: "printing",
                    "No print queue: {} is mode {mode:o}, which this user can neither read nor run; a Selkies queue needs the scheduler readable (Arch's cups package installs it for root alone)",
                    path.display()
                ),
                None => log::info!(
                    target: "printing",
                    "No CUPS scheduler on this host: documents printed into the spool are still handed over, but there is no Selkies queue to print to (cups-daemon and cups-filters provide one)"
                ),
            }
            return false;
        };
        let bundle = crate::commands::bundle::Bundle::locate().map(|b| b.libexec());
        let in_place = Self::runs_in_place(&cupsd, bundle.as_deref());
        let program = if in_place {
            cupsd.clone()
        } else {
            self.root.join("cupsd")
        };
        let staged = self.root.join("cupsd.new");
        let prepared = async {
            self.prepare(&server_bin, &data_dir)?;
            if !in_place {
                tokio::fs::copy(&cupsd, &staged).await?;
                tokio::fs::rename(&staged, &program).await?;
            }
            Ok::<(), std::io::Error>(())
        }
        .await;
        if let Err(e) = prepared {
            log::warn!(target: "printing", "No print queue: cannot set the scheduler up under {}: {e}", self.root.display());
            return false;
        }
        let args = [
            OsStr::new("-f"),
            OsStr::new("-c"),
            self.root.join("cupsd.conf").as_os_str(),
            OsStr::new("-s"),
            self.root.join("cups-files.conf").as_os_str(),
        ]
        .map(|a| a.to_os_string());
        let spawn = |exe: &Path| {
            let mut command = tokio::process::Command::new(exe);
            command
                .args(&args)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
            unsafe {
                command.pre_exec(|| {
                    libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM, 0, 0, 0);
                    Ok(())
                });
            }
            command.spawn()
        };
        let child = match spawn(&program) {
            Ok(child) => child,
            Err(_) => match spawn(&cupsd) {
                Ok(child) => child,
                Err(e) => {
                    log::warn!(target: "printing", "No print queue: the scheduler did not start: {e}");
                    return false;
                }
            },
        };
        self.process = Some(child);
        for _ in 0..100 {
            let exited = self
                .process
                .as_mut()
                .is_some_and(|c| matches!(c.try_wait(), Ok(Some(_))));
            if self.socket.exists() || exited {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        if !self.socket.exists() {
            log::warn!(
                target: "printing",
                "The print queue did not come up; its log is {}",
                self.root.join("error.log").display()
            );
            self.stop().await;
            return false;
        }
        log::info!(
            target: "printing",
            "Print queue {} listening on {}, spooling to {}, on {} paper",
            self.name, self.socket.display(), self.spool.display(), self.paper
        );
        true
    }

    /// End the scheduler: `SIGTERM`, then `SIGKILL` after five seconds.
    pub async fn stop(&mut self) {
        let Some(mut child) = self.process.take() else {
            return;
        };
        if matches!(child.try_wait(), Ok(Some(_))) {
            return;
        }
        if let Some(pid) = child.id() {
            let _ = nix::sys::signal::kill(
                nix::unistd::Pid::from_raw(pid as i32),
                nix::sys::signal::Signal::SIGTERM,
            );
        }
        if tokio::time::timeout(Duration::from_secs(5), child.wait())
            .await
            .is_err()
        {
            let _ = child.kill().await;
        }
    }
}

#[cfg(test)]
mod tests {
    //! The watcher, the scheduler's discovery, the state root's claim, and what is written there.

    use parking_lot::Mutex;

    use super::super::printing::document_name;
    use super::*;

    fn scratch() -> PathBuf {
        super::super::testing::scratch("selkies-spool")
    }

    #[tokio::test]
    async fn the_watcher_announces_whole_documents_once() {
        let root = scratch();
        let (spool, elsewhere) = (root.join("spool"), root.join("elsewhere"));
        std::fs::create_dir_all(&elsewhere).unwrap();
        let seen: Arc<Mutex<Vec<(String, u64)>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = seen.clone();
        let mut watcher = SpoolWatcher::start(
            spool.clone(),
            |name| document_name(name).is_some(),
            Arc::new(move |name: &str, size| sink.lock().push((name.into(), size))),
        )
        .unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        let settled = |count: usize| {
            let seen = seen.clone();
            async move {
                for _ in 0..60 {
                    if seen.lock().len() >= count {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                tokio::time::sleep(Duration::from_secs_f64(SETTLE_SECONDS + 0.3)).await;
                seen.lock().clone()
            }
        };

        std::fs::write(spool.join(".7.part"), vec![b'x'; 400]).unwrap();
        std::fs::rename(spool.join(".7.part"), spool.join("renamed.pdf")).unwrap();
        assert_eq!(
            settled(1).await,
            vec![("renamed.pdf".to_string(), 400)],
            "renamed into place: once, whole"
        );

        seen.lock().clear();
        {
            use std::io::Write;
            let mut f = std::fs::File::create(spool.join("written.pdf")).unwrap();
            f.write_all(b"%PDF").unwrap();
            f.flush().unwrap();
            tokio::time::sleep(Duration::from_millis(200)).await;
            f.write_all(&vec![b'x'; 1000]).unwrap();
        }
        assert_eq!(
            settled(1).await,
            vec![("written.pdf".to_string(), 1004)],
            "written in place: once, final size"
        );

        seen.lock().clear();
        std::fs::write(elsewhere.join("moved.pdf"), vec![b'x'; 1200]).unwrap();
        std::fs::rename(elsewhere.join("moved.pdf"), spool.join("moved.pdf")).unwrap();
        assert_eq!(
            settled(1).await,
            vec![("moved.pdf".to_string(), 1200)],
            "moved in from another directory"
        );

        seen.lock().clear();
        std::fs::write(spool.join("notes.txt"), b"text").unwrap();
        std::fs::write(spool.join(".hidden.pdf"), b"%PDF").unwrap();
        assert_eq!(
            settled(1).await,
            vec![],
            "other files and hidden ones are not announced"
        );
        watcher.stop();
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// The bundle's scheduler runs where it stands; a host's is copied, beside a bundle or not.

    #[test]
    fn only_the_bundles_scheduler_runs_in_place() {
        let bundle = Path::new("/opt/selkies-2.4.0/libexec/selkies");
        let bundled = bundle.join("cups/sbin/cupsd");
        let host = Path::new("/usr/sbin/cupsd");
        assert!(PrintQueue::runs_in_place(&bundled, Some(bundle)));
        assert!(!PrintQueue::runs_in_place(host, Some(bundle)));
        assert!(!PrintQueue::runs_in_place(host, None));
        assert!(!PrintQueue::runs_in_place(
            Path::new("/opt/selkies-2.4.0/libexec/selkies-other/cups/sbin/cupsd"),
            Some(bundle)
        ));
    }

    #[test]
    fn a_locked_scheduler_is_named_with_its_mode() {
        let root = scratch();
        let prefix = root.join("usr");
        let cupsd = prefix.join("sbin/cupsd");
        std::fs::create_dir_all(cupsd.parent().unwrap()).unwrap();
        std::fs::write(&cupsd, b"").unwrap();
        std::fs::set_permissions(&cupsd, std::fs::Permissions::from_mode(0o000)).unwrap();
        let path = cupsd.parent().unwrap().to_str().unwrap().to_string();
        assert_eq!(
            PrintQueue::programs_on(&path),
            None,
            "a scheduler this user cannot read serves no queue"
        );
        assert_eq!(
            PrintQueue::locked_scheduler_on(&path),
            Some((cupsd.clone(), 0)),
            "and is named with its mode"
        );
        std::fs::set_permissions(&cupsd, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::create_dir_all(prefix.join("lib/cups/daemon")).unwrap();
        std::fs::create_dir_all(prefix.join("lib/cups/filter")).unwrap();
        std::fs::write(prefix.join("lib/cups/daemon/cups-exec"), b"").unwrap();
        assert_eq!(
            PrintQueue::programs_on(&path),
            Some((cupsd, prefix.join("lib/cups"), prefix.join("share/cups"))),
            "a readable one is found with its program and data directories"
        );
        assert_eq!(
            PrintQueue::locked_scheduler_on(&path),
            None,
            "and nothing stands in its way"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_state_root_is_this_users_alone() {
        let tmp = scratch();
        let root = PrintQueue::state_root(None, &tmp);
        assert_eq!(
            root.parent(),
            Some(tmp.as_path()),
            "the state root falls back to the temporary directory"
        );
        let queue = PrintQueue::with_root(tmp.join("spool"), root.clone());
        assert!(
            queue.claim_root().is_ok(),
            "an absent root is created for this user alone"
        );
        assert_eq!(
            std::fs::symlink_metadata(&root).unwrap().mode() & 0o7777,
            0o700
        );
        assert!(
            queue.claim_root().is_ok(),
            "and taken again on the next start"
        );
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(
            queue.claim_root().is_err(),
            "a root others can write is refused"
        );
        std::fs::remove_dir(&root).unwrap();
        let planted = tmp.join("planted");
        std::fs::create_dir(&planted).unwrap();
        std::fs::set_permissions(&planted, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::os::unix::fs::symlink(&planted, &root).unwrap();
        assert!(
            queue.claim_root().is_err(),
            "a link planted at its name is refused"
        );
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn prepare_writes_custom_queue_name_and_replaces_stale_ppd() {
        let tmp = scratch();
        let server_bin = tmp.join("server-bin");
        let data_dir = tmp.join("data");
        std::fs::create_dir_all(server_bin.join("filter")).unwrap();
        std::fs::create_dir_all(server_bin.join("daemon")).unwrap();
        std::fs::create_dir_all(&data_dir).unwrap();
        let root = tmp.join("cups");
        let spool = tmp.join("spool");

        let mut default_q = PrintQueue::with_root(spool.clone(), root.clone());
        default_q.prepare(&server_bin, &data_dir).unwrap();
        assert!(root.join("ppd/Selkies.ppd").is_file());
        let conf = std::fs::read_to_string(root.join("printers.conf")).unwrap();
        assert!(conf.contains("<DefaultPrinter Selkies>\nInfo Selkies printer\n"));
        let conf = std::fs::read_to_string(root.join("cups-files.conf")).unwrap();
        assert!(
            conf.contains(&format!("\nPrintcap {}/printcap\n", root.display())),
            "the host's own /etc/printcap is not this queue's to write"
        );

        let mut custom_q = PrintQueue::with_root(spool.clone(), root.clone()).with_name("Local #1");
        custom_q.prepare(&server_bin, &data_dir).unwrap();
        assert!(
            !root.join("ppd/Selkies.ppd").exists(),
            "stale PPD from a previous queue name is removed"
        );
        assert!(root.join("ppd/Local-1.ppd").is_file());
        let conf = std::fs::read_to_string(root.join("printers.conf")).unwrap();
        assert!(conf.contains("<DefaultPrinter Local-1>\nInfo Local \\#1\n"));
        assert!(!conf.contains("<DefaultPrinter Selkies>"));

        // A symlinked ppd directory is refused rather than traversed.
        let elsewhere = tmp.join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        std::fs::remove_dir_all(root.join("ppd")).unwrap();
        std::os::unix::fs::symlink(&elsewhere, root.join("ppd")).unwrap();
        let mut sym_q = PrintQueue::with_root(spool, root).with_name("Local printer");
        assert!(
            sym_q.prepare(&server_bin, &data_dir).is_err(),
            "a symlinked ppd directory is refused"
        );

        std::fs::remove_dir_all(&tmp).unwrap();
    }
}
