//! The control socket: a second invocation of the binary sends a one-line
//! command to the running desktop, which is how a compositor keybinding opens
//! the menu. One command is answered on the same connection: `describe`, which
//! the server's Pelorus sends for the desktop's controls ([`crate::describe`]);
//! a client sends its lines, shuts its side for writing, and reads the answer.

use std::io::{Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Component, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

/// A command another process sent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Command {
    /// Open or close the start menu.
    ToggleMenu,
    /// Open or close the quick launcher.
    Launcher,
    /// Read the applications and settings again.
    Reload,
    /// Minimize every window, or restore them.
    ShowDesktop,
    /// Open a file manager window, on a folder when one is given.
    Files(Option<PathBuf>),
    /// Open the settings window, on a page by id when one is given.
    Settings(Option<String>),
    /// Ask for a name and make a folder on the desktop, on the cell last pointed at.
    NewFolder,
    /// Which displays have a window at their bar's edge: the window manager's word on
    /// whether each display's floating bar attaches to the edge, each display named by where
    /// its top-left corner sits.
    BarsAttached(Vec<((i32, i32), bool)>),
    /// Move the panel to the top or bottom edge (used by seamless clients opposite the host bar).
    PanelPosition(crate::config::PanelPosition),
    /// Temporarily force the panel flush (no floating margin) while a seamless client is active.
    PanelSeamless(bool),
    /// Describe every control the desktop shows, answered on the connection.
    Describe,
    /// Exit the desktop.
    Quit,
}

impl Command {
    /// The command for a line, as typed on the command line or sent over the
    /// socket: a word, followed for `files` by an optional path and for
    /// `settings` by an optional page id.
    ///
    /// # Arguments
    /// * `line` - The command, with or without leading dashes.
    pub fn parse(line: &str) -> Option<Command> {
        let line = line.trim();
        let (word, rest) = match line.split_once(char::is_whitespace) {
            Some((word, rest)) => (word, rest.trim()),
            None => (line, ""),
        };
        match word.trim_start_matches('-') {
            "toggle-menu" | "menu" => Some(Command::ToggleMenu),
            "launcher" => Some(Command::Launcher),
            "reload" => Some(Command::Reload),
            "show-desktop" => Some(Command::ShowDesktop),
            "files" => Some(Command::Files((!rest.is_empty()).then(|| PathBuf::from(rest)))),
            "settings" => Some(Command::Settings((!rest.is_empty()).then(|| rest.to_string()))),
            "new-folder" => Some(Command::NewFolder),
            "bar-attached" => Some(Command::BarsAttached(parse_bar_edges(rest))),
            "panel-position" => match rest.to_ascii_lowercase().as_str() {
                "top" => Some(Command::PanelPosition(crate::config::PanelPosition::Top)),
                "bottom" => Some(Command::PanelPosition(crate::config::PanelPosition::Bottom)),
                _ => None,
            },
            "panel-seamless" => match rest.to_ascii_lowercase().as_str() {
                "on" | "1" | "true" => Some(Command::PanelSeamless(true)),
                "off" | "0" | "false" => Some(Command::PanelSeamless(false)),
                _ => None,
            },
            pelorus::shell::DESCRIBE => Some(Command::Describe),
            "quit" | "exit" => Some(Command::Quit),
            _ => None,
        }
    }

    /// The line sent over the socket.
    pub fn line(&self) -> String {
        match self {
            Command::ToggleMenu => "toggle-menu".to_string(),
            Command::Launcher => "launcher".to_string(),
            Command::Reload => "reload".to_string(),
            Command::ShowDesktop => "show-desktop".to_string(),
            Command::Files(None) => "files".to_string(),
            Command::Files(Some(path)) => format!("files {}", path.display()),
            Command::Settings(None) => "settings".to_string(),
            Command::Settings(Some(page)) => format!("settings {page}"),
            Command::NewFolder => "new-folder".to_string(),
            Command::BarsAttached(edges) => {
                let list: Vec<String> = edges
                    .iter()
                    .map(|((x, y), attached)| format!("{x},{y}:{}", u8::from(*attached)))
                    .collect();
                format!("bar-attached {}", list.join(" "))
            }
            Command::PanelPosition(pos) => match pos {
                crate::config::PanelPosition::Top => "panel-position top".to_string(),
                crate::config::PanelPosition::Bottom => "panel-position bottom".to_string(),
            },
            Command::PanelSeamless(on) => {
                if *on {
                    "panel-seamless on".to_string()
                } else {
                    "panel-seamless off".to_string()
                }
            }
            Command::Describe => pelorus::shell::DESCRIBE.to_string(),
            Command::Quit => "quit".to_string(),
        }
    }
}

/// The displays a `bar-attached` line names: `x,y:1` for a display whose corner sits at `x,y`
/// with a window at its bar's edge, `x,y:0` for one without; a word that does not read is
/// skipped.
fn parse_bar_edges(text: &str) -> Vec<((i32, i32), bool)> {
    text.split_whitespace()
        .filter_map(|word| {
            let (origin, flag) = word.split_once(':')?;
            let (x, y) = origin.split_once(',')?;
            Some(((x.parse().ok()?, y.parse().ok()?), flag == "1"))
        })
        .collect()
}

/// The socket path: under the runtime directory, named after the display so
/// one desktop per session is reachable.
///
/// # Errors
/// Without a runtime directory, this user's fallback directory cannot be made or is refused
/// ([`selkies_draw::style::desktop_socket`]).
pub fn socket_path() -> std::io::Result<PathBuf> {
    selkies_draw::style::desktop_socket(|name| std::env::var(name).ok())
}

/// The listening side, owned by the running desktop.
pub struct Server {
    listener: UnixListener,
    path: PathBuf,
}

impl Server {
    /// Binds the control socket, replacing a stale one left by an earlier run.
    ///
    /// # Returns
    /// The server, or `None` when the socket cannot be created, its directory is refused, or
    /// its path is not absolute and free of `..`.
    pub fn bind() -> Option<Server> {
        let path = socket_path().ok()?;
        if !(path.is_absolute() && !path.components().any(|c| c == Component::ParentDir)) {
            return None;
        }
        if path.exists() && UnixStream::connect(&path).is_err() {
            let _ = std::fs::remove_file(&path);
        }
        let listener = UnixListener::bind(&path).ok()?;
        listener.set_nonblocking(true).ok()?;
        Some(Server { listener, path })
    }

    /// The descriptor to poll for readability.
    pub fn fd(&self) -> RawFd {
        self.listener.as_raw_fd()
    }

    /// Accepts every waiting connection and reads its commands, each with the connection it
    /// came on, which [`answer`] replies on.
    pub fn drain(&self) -> Vec<(Command, Rc<UnixStream>)> {
        let mut commands = Vec::new();
        while let Ok((mut stream, _)) = self.listener.accept() {
            let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
            let mut text = String::new();
            if stream.read_to_string(&mut text).is_ok() || !text.is_empty() {
                let stream = Rc::new(stream);
                for line in text.lines() {
                    if let Some(command) = Command::parse(line) {
                        commands.push((command, stream.clone()));
                    }
                }
            }
        }
        commands
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Writes an answer on a connection a command came on, as one line, giving up on a reader
/// that has not taken all of it within [`ANSWER_TIMEOUT`] rather than holding the desktop up:
/// the bound is on the whole answer, not on each write, so a reader taking a byte at a time
/// cannot stretch it.
pub fn answer(mut stream: &UnixStream, text: &str) {
    let deadline = Instant::now() + ANSWER_TIMEOUT;
    let line = format!("{text}\n");
    let mut rest = line.as_bytes();
    while !rest.is_empty() {
        let Some(left) = deadline
            .checked_duration_since(Instant::now())
            .filter(|left| !left.is_zero())
        else {
            return;
        };
        if stream.set_write_timeout(Some(left)).is_err() {
            return;
        }
        match stream.write(rest) {
            Ok(0) => return,
            Ok(written) => rest = &rest[written..],
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return,
        }
    }
}

/// The longest an answer may take to be written.
const ANSWER_TIMEOUT: Duration = Duration::from_millis(500);

/// Sends a command to the running desktop.
///
/// # Arguments
/// * `command` - The command.
///
/// # Errors
/// No desktop is listening, or the write failed.
pub fn send(command: Command) -> Result<(), String> {
    let path = socket_path().map_err(|e| format!("no control socket: {e}"))?;
    let mut stream =
        UnixStream::connect(&path).map_err(|e| format!("no running desktop at {}: {e}", path.display()))?;
    stream
        .write_all(format!("{}\n", command.line()).as_bytes())
        .map_err(|e| format!("{e}"))?;
    let _ = stream.shutdown(std::net::Shutdown::Write);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The window manager's word on the bars' edges reads back as it was sent, a word that
    /// does not read left out.
    #[test]
    fn bar_edges_round_trip_through_the_line() {
        let edges = vec![((0, 0), true), ((1920, -40), false)];
        let line = Command::BarsAttached(edges.clone()).line();
        assert_eq!(line, "bar-attached 0,0:1 1920,-40:0");
        assert_eq!(Command::parse(&line), Some(Command::BarsAttached(edges)));
        assert_eq!(
            Command::parse("bar-attached 0,0:1 junk"),
            Some(Command::BarsAttached(vec![((0, 0), true)]))
        );
    }

    #[test]
    fn parses_commands() {
        assert_eq!(Command::parse("--toggle-menu"), Some(Command::ToggleMenu));
        assert_eq!(Command::parse("reload\n"), Some(Command::Reload));
        assert_eq!(
            Command::parse("panel-position top"),
            Some(Command::PanelPosition(crate::config::PanelPosition::Top))
        );
        assert_eq!(
            Command::parse("panel-position bottom"),
            Some(Command::PanelPosition(crate::config::PanelPosition::Bottom))
        );
        assert_eq!(Command::parse("panel-position left"), None);
        assert_eq!(
            Command::parse("panel-seamless on"),
            Some(Command::PanelSeamless(true))
        );
        assert_eq!(
            Command::parse("panel-seamless off"),
            Some(Command::PanelSeamless(false))
        );
        assert_eq!(Command::PanelSeamless(true).line(), "panel-seamless on");
        assert_eq!(Command::PanelSeamless(false).line(), "panel-seamless off");
        assert_eq!(Command::parse("panel-seamless maybe"), None);
        assert_eq!(Command::parse("--launcher"), Some(Command::Launcher));
        assert_eq!(Command::Launcher.line(), "launcher");
        assert_eq!(Command::parse("show-desktop"), Some(Command::ShowDesktop));
        assert_eq!(Command::parse("files"), Some(Command::Files(None)));
        assert_eq!(Command::parse("--settings"), Some(Command::Settings(None)));
        assert_eq!(
            Command::parse("--settings wallpaper"),
            Some(Command::Settings(Some("wallpaper".to_string())))
        );
        assert_eq!(
            Command::Settings(Some("about".to_string())).line(),
            "settings about"
        );
        assert_eq!(
            Command::parse("--files /tmp/my dir"),
            Some(Command::Files(Some(PathBuf::from("/tmp/my dir"))))
        );
        assert_eq!(Command::parse("describe"), Some(Command::Describe));
        assert_eq!(Command::parse("dance"), None);
    }

    #[test]
    fn round_trips_over_socket() {
        let scratch = tempfile::Builder::new()
            .prefix("selkies-desktop-test-")
            .tempdir()
            .unwrap();
        let dir = scratch.path().to_path_buf();
        unsafe {
            std::env::set_var("XDG_RUNTIME_DIR", &dir);
            std::env::set_var("WAYLAND_DISPLAY", "test-0");
        }
        let server = Server::bind().expect("bind");
        send(Command::ShowDesktop).expect("send");
        std::thread::sleep(Duration::from_millis(50));
        let commands: Vec<Command> = server.drain().into_iter().map(|(c, _)| c).collect();
        assert_eq!(commands, vec![Command::ShowDesktop]);
        drop(server);
        assert!(!socket_path().unwrap().exists());
    }
}
