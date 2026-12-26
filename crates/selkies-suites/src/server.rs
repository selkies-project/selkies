/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The server under test, as a process the test owns.
//!
//! [`launch`] describes a server and [`Launch::start`] runs it: the environment is built from
//! nothing, so no variable of the shell running the suites reconfigures it; the port is one the
//! kernel just handed out, the home and the runtime directory are the run's own under the work
//! directory, and the X display is `E2E_DISPLAY`, never `DISPLAY`, because the suites resize the
//! root and inject input. The server is a session leader that the kernel kills with the thread
//! that started it, and [`Server`] ends its process group when dropped, so neither a panic nor a
//! killed run leaves one behind.
//!
//! Servers of one test binary take turns ([`SESSION`]): libtest runs tests on parallel threads,
//! and two servers on one display would resize it and scale it under each other.

use std::fs::File;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use tokio::sync::{Mutex, MutexGuard};

use crate::{http, on_path, private_dir, repo, server_binary, suite, tail, workdir};

/// Held by the one server of this test binary that is running.
static SESSION: Mutex<()> = Mutex::const_new(());

/// How long a server is given to answer `/api/status` after it starts.
const STARTUP: Duration = Duration::from_secs(75);
/// How long a server is given to exit on `SIGTERM` before its group is killed.
const SHUTDOWN: Duration = Duration::from_secs(10);
/// How long `pactl` is given to answer: a sound server that accepts a connection and then stops
/// answering would otherwise hold the test until the run's own timeout.
const PACTL: Duration = Duration::from_secs(10);
/// How far apart the pages of one address must connect: the server refuses a connection that
/// follows another from its address within half a second as a reconnect storm, and every page of
/// a suite comes from the loopback address.
const BETWEEN_PAGES: Duration = Duration::from_millis(600);
/// How often a condition on the log or on a process is looked at again.
const POLL: Duration = Duration::from_millis(50);

/// A server to start: its transport, its capture backend, and what its environment adds.
pub struct Launch {
    label: String,
    mode: String,
    wayland: bool,
    display: Option<String>,
    socket: Option<PathBuf>,
    port: Option<u16>,
    env: Vec<(String, String)>,
}

/// A WebSockets server on the X test display, whose log is named after `label`.
pub fn launch(label: &str) -> Launch {
    Launch {
        label: label.to_owned(),
        mode: "websockets".to_owned(),
        wayland: false,
        display: None,
        socket: None,
        port: None,
        env: Vec::new(),
    }
}

impl Launch {
    /// Capture from the server's own Wayland compositor in place of the X test display.
    pub fn wayland(mut self, wayland: bool) -> Launch {
        self.wayland = wayland;
        self
    }

    /// Serve over `mode` (`websockets` or `webrtc`).
    pub fn mode(mut self, mode: &str) -> Launch {
        mode.clone_into(&mut self.mode);
        self
    }

    /// Capture the X display `display` (a private server's) in place of the test display.
    pub fn display(mut self, display: &str) -> Launch {
        self.display = Some(display.to_owned());
        self
    }

    /// Serve on the Unix socket `socket` alone, with no port, as a server behind
    /// jupyter-server-proxy runs: nothing listens on TCP, and [`Server::ready`] waits for the
    /// socket to be bound.
    pub fn unix_socket(mut self, socket: &Path) -> Launch {
        self.socket = Some(socket.to_owned());
        self
    }

    /// Serve on `port` in place of a free one, as a later server must where a page's origin,
    /// and so what it stored, has to stay the same.
    pub fn port(mut self, port: u16) -> Launch {
        self.port = Some(port);
        self
    }

    /// Set `name` in the server's environment, over what the harness sets.
    pub fn env(mut self, name: &str, value: &str) -> Launch {
        self.env.push((name.to_owned(), value.to_owned()));
        self
    }

    /// Start the server and wait until `/api/status` answers.
    ///
    /// # Panics
    ///
    /// As [`Launch::spawn`] and [`Server::ready`] do.
    pub async fn start(self) -> Server {
        let server = self.spawn().await;
        server.ready().await;
        server
    }

    /// Start the server and return at once, for a test that meets it while it comes up;
    /// [`Server::ready`] is the wait [`Launch::start`] adds.
    ///
    /// Called from the test's own thread (a `#[tokio::test]` of the default flavor): the kernel
    /// ties the server's life to the thread that started it.
    ///
    /// # Panics
    ///
    /// When there is no server to run or no `E2E_DISPLAY` for an X11 server.
    pub async fn spawn(self) -> Server {
        let turn = SESSION.lock().await;
        watch_the_deadline();
        pulse_setup();
        let binary = server_binary();
        let binary = if binary.components().count() == 1 {
            on_path(&binary.to_string_lossy()).unwrap_or(binary)
        } else {
            binary
        };
        assert!(
            binary.is_file(),
            "no selkies server to run at {}: set SELKIES_TEST_SERVER or build target/release/selkies",
            binary.display()
        );
        let port = match (&self.socket, self.port) {
            (Some(_), _) => 0,
            (None, Some(port)) => port,
            (None, None) => free_port(),
        };
        let log = log_path(&self.label);
        let sink = File::create(&log).expect("the server log");
        let mut command = Command::new(&binary);
        command
            // Any argument runs the server alone; a bare selkies is the standalone desktop
            .arg(format!("--mode={}", self.mode))
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", private_dir("home"))
            .env("XDG_RUNTIME_DIR", private_dir("run"));
        if let Some(socket) = &self.socket {
            let _ = std::fs::remove_file(socket);
            command.arg("--unix-socket").arg(socket);
        } else {
            command.env("SELKIES_PORT", port.to_string());
        }
        command
            .env("SELKIES_ENABLE_BASIC_AUTH", "false")
            .env("SELKIES_MODE", &self.mode)
            .env("SELKIES_WEB_ROOT", repo().join("web/selkies-web-core/dist"))
            .env(
                "SELKIES_WAYLAND",
                if self.wayland { "true" } else { "false" },
            )
            .env("SELKIES_ENABLE_HTTPS", "false");
        // GPU visibility passes through, so `CUDA_VISIBLE_DEVICES=` keeps the encoders off a
        // host's GPUs.
        for name in ["CUDA_VISIBLE_DEVICES", "CUDA_DEVICE_ORDER"] {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        if !self.wayland {
            command.env("DISPLAY", self.display.clone().unwrap_or_else(test_display));
        }
        if let Some(pulse) = pulse_server() {
            command.env("PULSE_SERVER", pulse);
        }
        command
            .envs(self.env.iter().map(|(k, v)| (k, v)))
            .current_dir(workdir())
            .stdin(Stdio::null())
            .stdout(sink.try_clone().expect("the server log, for stdout"))
            .stderr(sink);
        tie_to_this_thread(&mut command);
        let child = command
            .spawn()
            .unwrap_or_else(|e| panic!("{} did not start: {e}", binary.display()));
        running_logs(|logs| logs.push(log.clone()));
        let subfolder = self
            .env
            .iter()
            .rev()
            .find(|(name, _)| name == "SELKIES_SUBFOLDER")
            .map(|(_, value)| value.trim_matches('/').to_owned())
            .unwrap_or_default();
        let status_path = if subfolder.is_empty() {
            "/api/status".to_owned()
        } else {
            format!("/{subfolder}/api/status")
        };
        Server {
            pid: child.id(),
            child: std::sync::Mutex::new(child),
            port,
            socket: self.socket,
            status_path,
            log,
            last_page: Mutex::new(None),
            pages: std::sync::Mutex::new(Vec::new()),
            _turn: turn,
        }
    }
}

/// Make `command`'s process a session leader the kernel kills with the thread that starts it, so
/// an externally killed run (a timeout skips every destructor) leaves nothing on the display.
pub(crate) fn tie_to_this_thread(command: &mut Command) {
    let parent = libc::pid_t::try_from(std::process::id()).expect("a process id");
    // SAFETY: the calls are async-signal-safe and touch nothing the parent shares; the closure
    // allocates nothing.
    unsafe {
        command.pre_exec(move || {
            libc::setsid();
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            // A parent that died between the fork and the prctl left no signal behind.
            if libc::getppid() != parent {
                return Err(std::io::Error::other("the test process is gone"));
            }
            Ok(())
        });
    }
}

/// What a page's socket task sends next; `None` closes the socket.
pub(crate) type PageSender = tokio::sync::mpsc::UnboundedSender<Option<tokio_websockets::Message>>;

/// A running server. Dropping it ends the server's process group; [`Server::stop`] is the orderly
/// end, and the drop what a panic leaves.
pub struct Server {
    child: std::sync::Mutex<Child>,
    pid: u32,
    port: u16,
    socket: Option<PathBuf>,
    /// The status route the startup wait polls: `/api/status` under the subfolder the launch
    /// names (`SELKIES_SUBFOLDER`), since a subfolder deployment moves every route.
    status_path: String,
    log: PathBuf,
    /// The connecting page's turn, holding when the server answered the last page.
    last_page: Mutex<Option<Instant>>,
    /// The pages that connected, for [`Server::stop`] to close.
    pages: std::sync::Mutex<Vec<PageSender>>,
    _turn: MutexGuard<'static, ()>,
}

impl Server {
    /// The server's process id, which leads its process group.
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// The port every route of the server is on; 0 for a server on a Unix socket.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// The data WebSocket's address, with `query` (`?role=viewer`, or nothing) appended.
    pub fn websocket(&self, query: &str) -> String {
        format!("ws://127.0.0.1:{}/api/websockets{query}", self.port)
    }

    /// Wait until a page may connect without being taken for a reconnect storm: until
    /// [`BETWEEN_PAGES`] after the server answered the last one. The page holds the turn while it
    /// connects and leaves the time of its own answer in it, because the server counts a
    /// connection from its handshake, which a page that connects while the server still probes
    /// the GPU waits for.
    pub(crate) async fn page_turn(&self) -> MutexGuard<'_, Option<Instant>> {
        let last = self.last_page.lock().await;
        if let Some(answered) = *last {
            tokio::time::sleep_until((answered + BETWEEN_PAGES).into()).await;
        }
        last
    }

    /// The server's exit status once it has exited.
    pub fn exited(&self) -> Option<std::process::ExitStatus> {
        self.child
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .try_wait()
            .ok()
            .flatten()
    }

    /// Wait for `/api/status`.
    ///
    /// # Panics
    ///
    /// When the server exits or stays silent through its startup; the message carries its log.
    pub async fn ready(&self) {
        if let Err(why) = self.came_up().await {
            panic!("{why}:\n{}", self.log_tail());
        }
    }

    /// Wait for `/api/status`, or for its socket to be bound for a server on a Unix socket; the
    /// error says how the server failed to come up, for a suite whose finding that is.
    pub async fn came_up(&self) -> Result<(), String> {
        let deadline = Instant::now() + STARTUP;
        loop {
            if let Some(socket) = &self.socket {
                if socket.exists() {
                    return Ok(());
                }
                if let Some(status) = self.exited() {
                    return Err(format!("selkies exited during startup ({status})"));
                }
                if Instant::now() >= deadline {
                    return Err(format!(
                        "selkies did not bind {} within {STARTUP:?}",
                        socket.display()
                    ));
                }
                tokio::time::sleep(POLL).await;
                continue;
            }
            let answer = http::request(
                self.port,
                "GET",
                &self.status_path,
                &[],
                &[],
                Duration::from_secs(2),
            )
            .await;
            if matches!(answer, Ok(ref response) if response.status == 200) {
                return Ok(());
            }
            if let Some(status) = self.exited() {
                return Err(format!("selkies exited during startup ({status})"));
            }
            if Instant::now() >= deadline {
                return Err(format!(
                    "selkies did not answer {} within {STARTUP:?}",
                    self.status_path
                ));
            }
            tokio::time::sleep(POLL).await;
        }
    }

    /// The length of the log now, in bytes: a mark for [`Server::saw`] and [`Server::log_from`].
    pub fn mark(&self) -> usize {
        std::fs::metadata(&self.log).map_or(0, |m| usize::try_from(m.len()).unwrap_or(usize::MAX))
    }

    /// The log from byte `mark` on.
    pub fn log_from(&self, mark: usize) -> String {
        let bytes = std::fs::read(&self.log).unwrap_or_default();
        String::from_utf8_lossy(bytes.get(mark..).unwrap_or_default()).into_owned()
    }

    /// Where the log is kept.
    pub fn log_path(&self) -> &Path {
        &self.log
    }

    /// The whole log.
    pub fn log(&self) -> String {
        self.log_from(0)
    }

    /// The end of the log, for a failure message.
    pub fn log_tail(&self) -> String {
        tail(&self.log(), 60)
    }

    /// When `needle` reached the log at or after `mark`, waiting up to `timeout` for it; `None`
    /// when it did not.
    pub async fn saw_at(&self, mark: usize, needle: &str, timeout: Duration) -> Option<Instant> {
        let deadline = Instant::now() + timeout;
        loop {
            if self.log_from(mark).contains(needle) {
                return Some(Instant::now());
            }
            if Instant::now() >= deadline {
                return None;
            }
            tokio::time::sleep(POLL).await;
        }
    }

    /// Whether `needle` reaches the log at or after `mark` within `timeout`.
    pub async fn saw(&self, mark: usize, needle: &str, timeout: Duration) -> bool {
        self.saw_at(mark, needle, timeout).await.is_some()
    }

    /// Whether `needle` stays out of the log from `mark` on for the whole of `window`.
    pub async fn stays_without(&self, mark: usize, needle: &str, window: Duration) -> bool {
        !self.saw(mark, needle, window).await
    }

    /// Give the server until `needle` reaches the log at or after `mark`, and `at_most` when it
    /// never does: the pause a step needs before the next one, which no check hangs on.
    pub async fn settle(&self, mark: usize, needle: &str, at_most: Duration) {
        self.saw(mark, needle, at_most).await;
    }

    /// Close the pages still connected, stop the server, and give the turn to the next one; the
    /// end of its log, for the failure message of the checks made on it.
    ///
    /// The server is asked to exit, as an operator stops it, and killed only when it does not
    /// within [`SHUTDOWN`].
    pub async fn stop(self) -> String {
        for page in self
            .pages
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .drain(..)
        {
            let _ = page.send(None);
        }
        self.signal(libc::SIGTERM);
        let deadline = Instant::now() + SHUTDOWN;
        while Instant::now() < deadline && self.exited().is_none() {
            tokio::time::sleep(POLL).await;
        }
        self.log_tail()
    }

    /// Count `page` among the pages [`Server::stop`] closes.
    pub(crate) fn attach(&self, page: PageSender) {
        self.pages
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(page);
    }

    /// Send `signal` to the server's process group, which it leads.
    fn signal(&self, signal: libc::c_int) {
        if let Ok(pid) = libc::pid_t::try_from(self.pid) {
            // SAFETY: a signal to a process group this test started; no memory is involved.
            unsafe {
                libc::kill(-pid, signal);
            }
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if self.exited().is_none() {
            // A test that panicked still holds its pages' sockets on this thread, and a server
            // waits for those: it is given a moment, not the whole of SHUTDOWN.
            self.signal(libc::SIGTERM);
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline && self.exited().is_none() {
                std::thread::sleep(POLL);
            }
        }
        // Whatever the server started and left in its group goes with it.
        self.signal(libc::SIGKILL);
        let _ = self
            .child
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .wait();
        running_logs(|logs| logs.retain(|log| *log != self.log));
    }
}

/// Run `with` on the logs of the servers of this process that are running.
fn running_logs(with: impl FnOnce(&mut Vec<PathBuf>)) {
    static RUNNING: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());
    with(
        &mut RUNNING
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    );
}

/// Hold the suite to `SELKIES_SUITE_DEADLINE`, the budget in seconds its runner gives it: at the
/// deadline the end of every running server's log is printed and the process exits, taking its
/// servers with it. The runner's own kill, a minute later, would leave no such record; libtest
/// names the tests still running as they pass a minute, and every wait of the harness is bounded,
/// so what is left to say is what the servers were doing.
fn watch_the_deadline() {
    static WATCHING: std::sync::Once = std::sync::Once::new();
    WATCHING.call_once(|| {
        let Some(budget) = std::env::var("SELKIES_SUITE_DEADLINE")
            .ok()
            .and_then(|seconds| seconds.parse::<f64>().ok())
            .filter(|seconds| seconds.is_finite() && *seconds > 0.0)
        else {
            return;
        };
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs_f64(budget));
            let mut said = format!("FAIL  [{}] the suite ran past {budget:.0}s\n", suite());
            running_logs(|logs| {
                for log in logs.iter() {
                    let text = String::from_utf8_lossy(&std::fs::read(log).unwrap_or_default())
                        .into_owned();
                    said.push_str(&format!("--- {} ---\n{}\n", log.display(), tail(&text, 40)));
                }
            });
            // Straight to the descriptor: libtest holds what a running test prints.
            let _ = std::io::Write::write_all(&mut std::io::stderr(), said.as_bytes());
            std::process::exit(124);
        });
    });
}

/// The X display the suites drive.
///
/// # Panics
///
/// When `E2E_DISPLAY` is unset.
pub fn test_display() -> String {
    std::env::var("E2E_DISPLAY")
        .ok()
        .filter(|d| !d.is_empty())
        .expect(
            "E2E_DISPLAY is not set: point it at a throwaway X server for the suites to drive \
             (see tests/README.md). DISPLAY is not inherited, because these suites resize the \
             root and inject input.",
        )
}

/// A loopback port nothing is listening on, from the kernel's own pool.
///
/// # Panics
///
/// When the kernel hands out no port.
pub fn free_port() -> u16 {
    std::net::TcpListener::bind(("127.0.0.1", 0))
        .and_then(|probe| probe.local_addr())
        .expect("a free loopback port")
        .port()
}

/// The log of the next server named `label`: `<suite>-<label>.log` in the work directory, and
/// `<suite>-<label>.<n>.log` for each further server of that name in this process.
fn log_path(label: &str) -> PathBuf {
    static HANDED_OUT: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
    let stem = format!("{}-{label}", suite());
    let mut handed_out = HANDED_OUT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let earlier = handed_out.iter().filter(|s| **s == stem).count();
    handed_out.push(stem.clone());
    workdir().join(if earlier == 0 {
        format!("{stem}.log")
    } else {
        format!("{stem}.{earlier}.log")
    })
}

/// Run `command` to its end within `limit`; its standard output, or `None` when it could not
/// run, failed, or was still running at the limit (it is killed then).
pub fn output_within(command: &mut Command, limit: Duration) -> Option<String> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + limit;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(5)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    let output = child.wait_with_output().ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

/// What a command run to its end left: its exit status and both streams.
pub struct Ran {
    pub status: std::process::ExitStatus,
    pub stdout: String,
    pub stderr: String,
}

/// Run `command` to its end within `limit`, its streams kept in the work directory so no pipe
/// can fill; the error is that it could not start or was still running at the limit (it is
/// killed then).
pub fn run_within(command: &mut Command, limit: Duration) -> Result<Ran, String> {
    static RUNS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let run = RUNS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let kept = |stream: &str| workdir().join(format!("{}-run{run}.{stream}", suite()));
    let (out, err) = (kept("stdout"), kept("stderr"));
    let sink = |path: &Path| File::create(path).map_err(|e| format!("{}: {e}", path.display()));
    let mut child = command
        .stdin(Stdio::null())
        .stdout(sink(&out)?)
        .stderr(sink(&err)?)
        .spawn()
        .map_err(|e| format!("did not start: {e}"))?;
    let deadline = Instant::now() + limit;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("still running after {limit:?}"));
            }
        }
    };
    let read = |path: &Path| {
        String::from_utf8_lossy(&std::fs::read(path).unwrap_or_default()).into_owned()
    };
    let ran = Ran {
        status,
        stdout: read(&out),
        stderr: read(&err),
    };
    let _ = std::fs::remove_file(out);
    let _ = std::fs::remove_file(err);
    Ok(ran)
}

/// `pactl` with `args`, bounded.
fn pactl(pactl: &Path, args: &[&str]) -> Option<String> {
    output_within(Command::new(pactl).args(args), PACTL)
}

/// Make sure the `output` null sink the audio capture reads through its monitor exists and is the
/// default, as the deployed layout has it. Without `pactl` the sink has to exist already; only
/// the audio checks depend on it.
fn pulse_setup() {
    let Some(tool) = on_path("pactl") else {
        return;
    };
    let Some(sources) = pactl(&tool, &["list", "short", "sources"]) else {
        return;
    };
    if !sources.contains("output.monitor") {
        pactl(
            &tool,
            &[
                "load-module",
                "module-null-sink",
                "sink_name=output",
                "rate=48000",
                "channels=2",
            ],
        );
    }
    pactl(&tool, &["set-default-sink", "output"]);
}

/// The sound server's address as libpulse takes it in `PULSE_SERVER`: the one the environment
/// names, else the one `pactl info` reports. The server runs under a runtime directory of the
/// run's own, where libpulse would look for a sound server that is not there.
fn pulse_server() -> Option<String> {
    if let Ok(named) = std::env::var("PULSE_SERVER")
        && !named.is_empty()
    {
        return Some(named);
    }
    let info = pactl(&on_path("pactl")?, &["info"])?;
    info.lines()
        .find_map(|line| line.strip_prefix("Server String:"))
        .map(|address| address.trim().to_owned())
}

#[cfg(test)]
mod tests {
    use futures::SinkExt;
    use tokio_websockets::{Message, ServerBuilder};

    use super::*;
    use crate::Client;

    /// The second page stays clear of the reconnect debounce where the first one's handshake was
    /// held, as a server that still probes its GPU holds it.
    #[tokio::test]
    async fn a_page_keeps_its_distance_from_the_last_ones_answer() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("a loopback port");
        let mut process = Command::new("sleep");
        process.arg("60");
        tie_to_this_thread(&mut process);
        let child = process.spawn().expect("a process for the server to own");
        let server = Server {
            pid: child.id(),
            child: std::sync::Mutex::new(child),
            port: listener.local_addr().expect("the port").port(),
            socket: None,
            status_path: String::new(),
            log: PathBuf::new(),
            last_page: Mutex::new(None),
            pages: std::sync::Mutex::new(Vec::new()),
            _turn: SESSION.lock().await,
        };
        let answering = async {
            let mut handshakes = Vec::new();
            for held in [BETWEEN_PAGES, Duration::ZERO] {
                let (stream, _) = listener.accept().await.expect("a page");
                tokio::time::sleep(held).await;
                let (_, mut page) = ServerBuilder::new()
                    .accept(stream)
                    .await
                    .expect("a WebSocket");
                handshakes.push(Instant::now());
                page.send(Message::text("MODE websockets"))
                    .await
                    .expect("the page takes its first message");
            }
            handshakes[1] - handshakes[0]
        };
        let connecting = async {
            let first = Client::connect(&server, "").await;
            (first, Client::connect(&server, "").await)
        };
        let (apart, _pages) = tokio::join!(answering, connecting);
        assert!(
            apart >= Duration::from_millis(500),
            "handshakes {apart:?} apart"
        );
    }
}
