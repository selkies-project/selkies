/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The display control socket: `selkies resize` on a Wayland session.
//!
//! On X11 `selkies resize` sizes the X server's screen itself through RandR, as any client of
//! the server may. On Wayland the display server is this process's compositor, which serves no
//! protocol that lets a client size its outputs, so the server answers `selkies resize` on a
//! Unix socket of its own in `XDG_RUNTIME_DIR`, named for the compositor's Wayland socket
//! ([`SOCKET_PREFIX`] and that name), and the command asks the one its `WAYLAND_DISPLAY` names
//! ([`request_resize`]). Several servers sharing a runtime directory each answer for their own
//! screen, and a command without a Wayland display, or whose display no server answers for,
//! resizes the X server `DISPLAY` names as before.
//!
//! The socket is the session user's: it is made mode 0600 in the runtime directory, and a
//! connection from another uid is closed unanswered. It takes one request a connection,
//! `resize WxH`, sizes the primary's screen (output 0, the screen the window manager and every
//! application see) to it at the screen's scale, fitted under the RandR ceiling as on X11, and
//! answers the size realized as the X11 path prints it, `(w, h)`, or `None`. A size is refused
//! where the screen would cover another display's output, which the session's layout never
//! lets two outputs do, and where it would leave the view a client streams outside the screen:
//! a streamed screen shrinks with its client's own resize, which sizes both. The socket is
//! served on a thread of its own, since every compositor call blocks on the compositor
//! thread's answer.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::time::Duration;

use log::{debug, info, warn};

use super::geometry::fit_res;
use super::wayland::{WAYLAND_SCREEN_OUTPUT_ID, wayland_output_id};
use super::xrandr::{MAX_HEIGHT, MAX_WIDTH, parse_wh};

/// The control socket's name in `XDG_RUNTIME_DIR` ahead of the Wayland socket's it answers for.
pub const SOCKET_PREFIX: &str = "selkies-display-";

/// How long the server waits for a request to arrive and its answer to be taken.
const SERVE_TIMEOUT: Duration = Duration::from_secs(5);

/// How long the command waits for the answer: past the server's longest resize, three
/// compositor calls of two seconds each, and a request queued behind another.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(20);

/// The longest request line read.
const MAX_REQUEST: u64 = 64;

/// The socket answering for the Wayland socket `display`, where the runtime directory is named
/// and absolute and `display` is a socket's plain name.
fn socket_path(display: &str) -> Option<PathBuf> {
    let plain = !display.is_empty()
        && display
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        && display != "."
        && display != "..";
    if !plain {
        return None;
    }
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(format!("{SOCKET_PREFIX}{display}")))
}

/// Serve the control socket for the compositor this process runs, whose Wayland socket is
/// `display`; nothing where there is no runtime directory or another server already answers
/// on the socket.
#[expect(
    clippy::disallowed_methods,
    reason = "the socket's own path in the runtime directory, which no request names"
)]
pub fn serve(display: &str) {
    let Some(path) = socket_path(display) else {
        debug!(target: "display", "no runtime directory; the display control socket is not served");
        return;
    };
    if UnixStream::connect(&path).is_ok() {
        warn!(target: "display", "{} answers for another server; selkies resize reaches that one", path.display());
        return;
    }
    let _ = std::fs::remove_file(&path);
    let listener = match UnixListener::bind(&path) {
        Ok(listener) => listener,
        Err(e) => {
            warn!(target: "display", "{}: the display control socket is not served: {e}", path.display());
            return;
        }
    };
    if let Err(e) = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)) {
        warn!(target: "display", "{}: the display control socket is not served: {e}", path.display());
        let _ = std::fs::remove_file(&path);
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("selkies-display-control".to_string())
        .spawn(move || {
            for stream in listener.incoming().flatten() {
                answer(stream);
            }
        });
    match spawned {
        Ok(_) => debug!(target: "display", "selkies resize is answered on {}", path.display()),
        Err(e) => warn!(target: "display", "the display control socket is not served: {e}"),
    }
}

/// Answer one connection, closing it unanswered where its peer is another user.
fn answer(mut stream: UnixStream) {
    let ours = nix::sys::socket::getsockopt(&stream, nix::sys::socket::sockopt::PeerCredentials)
        .is_ok_and(|peer| peer.uid() == nix::unistd::getuid().as_raw());
    if !ours {
        return;
    }
    let _ = stream.set_read_timeout(Some(SERVE_TIMEOUT));
    let _ = stream.set_write_timeout(Some(SERVE_TIMEOUT));
    let mut line = String::new();
    if BufReader::new((&stream).take(MAX_REQUEST))
        .read_line(&mut line)
        .is_err()
    {
        return;
    }
    let reply = match parse_request(&line) {
        Some((w, h)) => match resize_screen(w, h) {
            Some((w, h)) => format!("({w}, {h})\n"),
            None => "None\n".to_string(),
        },
        None => "None\n".to_string(),
    };
    let _ = stream.write_all(reply.as_bytes());
}

/// The size a `resize WxH` request names, `None` for anything else.
fn parse_request(line: &str) -> Option<(i32, i32)> {
    let size = line
        .trim_end_matches(['\r', '\n'])
        .strip_prefix("resize ")?;
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let (w, h) = size.split_once('x')?;
    if !digits(w) || !digits(h) {
        return None;
    }
    parse_wh(size)
}

/// Whether the screen at `screen`, a `(x, y, width, height)` rectangle, would cover an output
/// of `outputs` other than the screen and the view on it, which belong to another display.
fn covers_another_display(screen: (i32, i32, i32, i32), outputs: &[pixelflux::OutputDesc]) -> bool {
    let primary_view = wayland_output_id(None);
    let (x, y, w, h) = screen;
    outputs
        .iter()
        .filter(|o| o.0 != WAYLAND_SCREEN_OUTPUT_ID && o.0 != primary_view)
        .any(|o| x < o.1 + o.3 && o.1 < x + w && y < o.2 + o.4 && o.2 < y + h)
}

/// Size the primary's screen to `width` x `height` at its scale, fitted under the RandR
/// ceiling; the size realized, or `None` where no compositor runs, the size would cover
/// another display, or the compositor refused it.
fn resize_screen(width: i32, height: i32) -> Option<(i32, i32)> {
    let compositor = pixelflux::running_compositor()?;
    let outputs = compositor.list_outputs().ok()?;
    let screen = outputs.iter().find(|o| o.0 == WAYLAND_SCREEN_OUTPUT_ID)?;
    let (w, h) = fit_res(width, height, MAX_WIDTH, MAX_HEIGHT);
    if covers_another_display((screen.1, screen.2, w, h), &outputs) {
        warn!(target: "display", "selkies resize: {w}x{h} would cover another display; the primary screen keeps its size");
        return None;
    }
    if !compositor
        .resize_output(WAYLAND_SCREEN_OUTPUT_ID, w, h, screen.5)
        .unwrap_or(false)
    {
        warn!(target: "display", "selkies resize: the compositor refused {w}x{h} for the primary screen; a screen a client streams shrinks with that client's resize");
        return None;
    }
    let realized = compositor
        .list_outputs()
        .ok()?
        .into_iter()
        .find(|o| o.0 == WAYLAND_SCREEN_OUTPUT_ID)
        .map(|o| (o.3, o.4))?;
    info!(target: "display", "selkies resize sized the primary screen to {}x{}", realized.0, realized.1);
    Some(realized)
}

/// Ask the server answering for this session's Wayland display (`WAYLAND_DISPLAY`) to resize
/// its screen to `resolution`: its answer, `(w, h)` or `None`, or nothing where no server
/// answers for that display, which leaves the caller to resize an X server itself. Once a
/// server took the request its answer stands, a lost one reading `None`, since it may still be
/// resizing.
pub fn request_resize(resolution: &str) -> Option<String> {
    let display = std::env::var("WAYLAND_DISPLAY").ok()?;
    let stream = UnixStream::connect(socket_path(&display)?).ok()?;
    let answer = || -> Option<String> {
        stream.set_read_timeout(Some(ANSWER_TIMEOUT)).ok()?;
        stream.set_write_timeout(Some(ANSWER_TIMEOUT)).ok()?;
        (&stream)
            .write_all(format!("resize {resolution}\n").as_bytes())
            .ok()?;
        let mut reply = String::new();
        BufReader::new((&stream).take(MAX_REQUEST))
            .read_line(&mut reply)
            .ok()?;
        let reply = reply.trim();
        (!reply.is_empty()).then(|| reply.to_string())
    };
    Some(answer().unwrap_or_else(|| "None".to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_resize_request_names_a_positive_size_in_digits_alone() {
        assert_eq!(parse_request("resize 1920x1080\n"), Some((1920, 1080)));
        assert_eq!(parse_request("resize 1280x720"), Some((1280, 720)));
        assert_eq!(parse_request("resize 0x720\n"), None);
        assert_eq!(parse_request("resize -1x720\n"), None);
        assert_eq!(parse_request("resize 1280x\n"), None);
        assert_eq!(parse_request("resize +1280x720\n"), None);
        assert_eq!(parse_request("resize 1280x720 extra\n"), None);
        assert_eq!(parse_request("scale 2\n"), None);
    }

    #[test]
    fn a_socket_is_named_for_a_plain_wayland_socket_name_alone() {
        let named =
            |d: &str| socket_path(d).and_then(|p| p.file_name()?.to_str().map(str::to_string));
        if std::env::var_os("XDG_RUNTIME_DIR").is_some_and(|d| PathBuf::from(d).is_absolute()) {
            assert_eq!(
                named("wayland-0").as_deref(),
                Some("selkies-display-wayland-0")
            );
        }
        assert_eq!(named(""), None);
        assert_eq!(named(".."), None);
        assert_eq!(named("../wayland-0"), None);
        assert_eq!(named("/run/user/1000/wayland-0"), None);
    }

    #[test]
    fn the_screen_may_not_grow_over_another_displays_output() {
        let outputs = [
            (0, 0, 0, 1920, 1080, 1.0, false),
            (1, 0, 0, 1920, 1080, 1.0, true),
            (2, 1920, 0, 1280, 1080, 1.0, true),
        ];
        assert!(!covers_another_display((0, 0, 1920, 1080), &outputs));
        assert!(!covers_another_display((0, 0, 1280, 720), &outputs));
        assert!(covers_another_display((0, 0, 3840, 1080), &outputs));
        assert!(!covers_another_display((0, 0, 3840, 1080), &outputs[..2]));
    }
}
