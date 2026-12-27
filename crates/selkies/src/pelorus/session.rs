/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The session as Pelorus asks it: the window manager for its windows, the applications for their
//! controls, the desktop shell for its own description, and the user's shell for a command.

use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use ::pelorus::atspi::Bus;
use ::pelorus::{Element, Miss, Placement, shell};
use pixelflux::wm::{DesktopView, Request, WindowId, WindowView};

use super::surfaces::Shell;
use super::{TREE_BUDGET, Unreadable};

/// Why there is no view of the desktop, as a caller is told.
pub const NO_VIEW: &str = "No window manager runs in this session";

/// What a caller could change about it.
pub const NO_VIEW_HINT: &str = " (--wm is off)";

/// How long the shell may take to answer.
const SHELL_TIMEOUT: Duration = Duration::from_millis(800);

/// The most bytes of the shell's answer read; a longer one is refused.
const SHELL_ANSWER_LIMIT: usize = 4 << 20;

/// The connection to the session's accessibility bus, made on the first read and again after
/// one that failed, since the bus comes and goes with the session's applications.
static BUS: Mutex<Option<Bus>> = Mutex::new(None);

/// The window manager's view of the desktop; `None` where none runs.
pub fn desktop_view() -> Option<DesktopView> {
    crate::wm::desktop_view()
}

/// Have the window manager act on a window; whether it knows one of that number.
pub fn window_request(id: WindowId, request: Request) -> bool {
    crate::wm::window_request(id, request)
}

/// The controls of a window, as its application tells them over the accessibility bus.
pub fn window_tree(window: &WindowView, placement: &Placement) -> Result<Element, Unreadable> {
    let pid = window.info.pid.ok_or(Unreadable::NoProcess)?;
    let read = accessibility_bus()?.window_tree(pid, &window.info.title, placement, TREE_BUDGET);
    read.map_err(|miss| {
        if miss == Miss::Absent {
            *BUS.lock().unwrap_or_else(|p| p.into_inner()) = None;
        }
        Unreadable::Miss(miss)
    })
}

/// The session's accessibility bus, connected on the first call and again after a read found
/// it gone. The lock is held only to take the connection, never across a read: a read makes
/// D-Bus calls per control, each waiting out its timeout on an application that stopped
/// answering, and every other read of the desktop would queue behind it.
fn accessibility_bus() -> Result<Bus, Unreadable> {
    let mut bus = BUS.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(bus) = bus.as_ref() {
        return Ok(bus.clone());
    }
    let address = crate::wm::session_bus_address();
    let connected = Bus::connect(address.as_deref()).map_err(Unreadable::NoBus)?;
    *bus = Some(connected.clone());
    Ok(connected)
}

/// Ends all that a command runs, unless it is [`over`](Self::over) before: the shell and what it
/// started, which its own end would leave running.
pub struct Ending(Option<nix::unistd::Pid>);

impl Ending {
    /// Of a command of [`shell`], which leads a process group of its own.
    pub fn of(child: &tokio::process::Child) -> Ending {
        let id = child.id().and_then(|id| i32::try_from(id).ok());
        Ending(id.map(nix::unistd::Pid::from_raw))
    }

    /// The shell has ended by itself: what it left in the background goes on.
    pub fn over(mut self) {
        self.0 = None;
    }
}

impl Drop for Ending {
    fn drop(&mut self) {
        if let Some(group) = self.0 {
            let _ = nix::sys::signal::killpg(group, nix::sys::signal::Signal::SIGKILL);
        }
    }
}

/// What runs a command line as the session's user, in the session's environment.
pub fn shell(command: &str) -> tokio::process::Command {
    let mut shell = match crate::wm::session_env() {
        Some(env) => tokio::process::Command::from(env.command("sh")),
        #[expect(
            clippy::disallowed_methods,
            reason = "the shell tool's command, run where command_enabled allows it"
        )]
        None => tokio::process::Command::new("sh"),
    };
    shell.args(["-c", command]).process_group(0);
    shell
}

/// Ask the running shell to describe itself; `None` where no shell answers. The whole exchange
/// is held to [`SHELL_TIMEOUT`]: the connection is made without blocking, so a shell that has
/// stopped accepting and left its backlog full is refused at once rather than waited on, and
/// the answer is read against one deadline rather than a timeout per read, which a peer
/// trickling bytes could stretch without end.
pub fn read_shell() -> Option<Shell> {
    use nix::sys::socket::{self, AddressFamily, SockFlag, SockType, UnixAddr, sockopt};

    let deadline = Instant::now() + SHELL_TIMEOUT;
    let env = crate::wm::launch_env()?;
    let path = selkies_draw::style::desktop_socket(|name| env.get(name).cloned()).ok()?;
    let fd = socket::socket(
        AddressFamily::Unix,
        SockType::Stream,
        SockFlag::SOCK_NONBLOCK | SockFlag::SOCK_CLOEXEC,
        None,
    )
    .ok()?;
    socket::connect(fd.as_raw_fd(), &UnixAddr::new(&path).ok()?).ok()?;
    let mut stream = UnixStream::from(fd);
    stream.set_nonblocking(false).ok()?;
    let pid = socket::getsockopt(&stream, sockopt::PeerCredentials)
        .ok()
        .and_then(|credentials| u32::try_from(credentials.pid()).ok())?;
    stream.set_write_timeout(Some(SHELL_TIMEOUT)).ok()?;
    stream
        .write_all(format!("{}\n", shell::DESCRIBE).as_bytes())
        .ok()?;
    stream.shutdown(std::net::Shutdown::Write).ok()?;
    let mut answer = Vec::new();
    let mut chunk = [0u8; 64 * 1024];
    loop {
        let left = deadline
            .checked_duration_since(Instant::now())
            .filter(|left| !left.is_zero())?;
        stream.set_read_timeout(Some(left)).ok()?;
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => {
                answer.extend_from_slice(&chunk[..read]);
                if answer.len() > SHELL_ANSWER_LIMIT {
                    return None;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return None,
        }
    }
    let description = serde_json::from_slice(answer.trim_ascii()).ok()?;
    Some(Shell { pid, description })
}
