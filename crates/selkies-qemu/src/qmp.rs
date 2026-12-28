// SPDX-License-Identifier: MPL-2.0
/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Minimal QEMU Machine Protocol (QMP) handover for `-display dbus,p2p=yes`.
//!
//! When QEMU runs with `-display dbus,p2p=yes`, it does not bind a D-Bus listening socket;
//! instead a client connects to the VM's QMP Unix socket, runs `qmp_capabilities`, passes one end
//! of a freshly created Unix socket pair with `getfd` (`SCM_RIGHTS`), and attaches it via
//! `add_client` with `protocol: "@dbus-display"`. The other end of the pair then speaks
//! peer-to-peer D-Bus directly with QEMU, requiring no `dbus-daemon`.

use std::io::IoSlice;
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::net::UnixStream as StdUnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rustix::net::{SendAncillaryBuffer, SendAncillaryMessage, SendFlags, sendmsg};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Interest};
use tokio::net::UnixStream;
use tokio::time::timeout;

/// Protocol token QEMU's `add_client` QMP command expects for `-display dbus,p2p=yes`.
pub const QMP_DBUS_DISPLAY_PROTOCOL: &str = "@dbus-display";

const QMP_TIMEOUT: Duration = Duration::from_secs(10);
const FD_NAME: &str = "selkies-dbus0";
const MAX_LINE_BYTES: usize = 64 * 1024;
const MAX_SKIPPED_EVENTS: usize = 128;

/// Opens a peer-to-peer D-Bus socket pair against a QEMU instance listening on QMP `path`.
///
/// The returned `StdUnixStream` is ready for `zbus::connection::Builder::unix_stream(...).p2p()`.
///
/// # Errors
///
/// Connecting to `path`, negotiating QMP capabilities, transferring the descriptor over
/// `SCM_RIGHTS`, or registering `@dbus-display` may fail or time out.
pub async fn open_dbus_p2p(path: &Path) -> Result<StdUnixStream, String> {
    let stream = timeout(QMP_TIMEOUT, UnixStream::connect(path))
        .await
        .map_err(|_| format!("QMP connect {} timed out", path.display()))?
        .map_err(|error| format!("QMP connect {}: {error}", path.display()))?;
    open_dbus_p2p_over(stream).await
}

/// Status of a `qemu-vdagent` chardev discovered via QMP `query-chardev`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VdagentStatus {
    /// QEMU has no `qemu-vdagent` chardev configured; guest clipboard cannot work.
    Absent,
    /// QEMU has a `qemu-vdagent` chardev; `frontend_open` reports whether a guest `spice-vdagent`
    /// is currently attached.
    Present { frontend_open: bool },
}

/// Queries QEMU over QMP `query-chardev` to determine whether a `qemu-vdagent` clipboard backend
/// is configured and whether a guest agent currently has it open.
///
/// # Errors
///
/// Connecting to `path`, negotiating QMP capabilities, or running `query-chardev` may fail or
/// time out.
pub async fn query_vdagent(path: &Path) -> Result<VdagentStatus, String> {
    let stream = timeout(QMP_TIMEOUT, UnixStream::connect(path))
        .await
        .map_err(|_| format!("QMP connect {} timed out", path.display()))?
        .map_err(|error| format!("QMP connect {}: {error}", path.display()))?;
    query_vdagent_over(stream).await
}

/// Runs `qmp_capabilities` + `query-chardev` over an established QMP socket.
///
/// # Errors
///
/// Returns an error if the QMP greeting, `qmp_capabilities`, or `query-chardev` fails.
pub async fn query_vdagent_over(stream: UnixStream) -> Result<VdagentStatus, String> {
    let mut reader = BufReader::new(stream);
    let value = timeout(QMP_TIMEOUT, async {
        let greeting = read_json_line(&mut reader).await?;
        if greeting.get("QMP").is_none() {
            return Err("unexpected QMP greeting banner".to_owned());
        }
        send_command(&mut reader, &json!({ "execute": "qmp_capabilities" }), None).await?;
        send_command(&mut reader, &json!({ "execute": "query-chardev" }), None).await
    })
    .await
    .map_err(|_| "QMP query-chardev timed out".to_owned())??;

    let Some(entries) = value.as_array() else {
        return Ok(VdagentStatus::Absent);
    };
    let mut found = false;
    let mut open = false;
    for entry in entries {
        let is_vdagent = entry
            .get("filename")
            .and_then(Value::as_str)
            .is_some_and(|name| name.contains("qemu-vdagent"));
        if is_vdagent {
            found = true;
            if entry
                .get("frontend-open")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                open = true;
            }
        }
    }
    Ok(if found {
        VdagentStatus::Present {
            frontend_open: open,
        }
    } else {
        VdagentStatus::Absent
    })
}

/// The render node of the GPU the QEMU at `path` draws its display on, where it says so or can be
/// seen to; `None` too where its display does without a GPU.
pub async fn render_node(path: &Path) -> Option<PathBuf> {
    let ask = async {
        let stream = UnixStream::connect(path).await.ok()?;
        let qemu = stream.peer_cred().ok().and_then(|peer| peer.pid());
        let mut reader = BufReader::new(stream);
        read_json_line(&mut reader).await.ok()?.get("QMP")?;
        let negotiate = json!({ "execute": "qmp_capabilities" });
        send_command(&mut reader, &negotiate, None).await.ok()?;
        let query = json!({ "execute": "query-display-options" });
        let options = send_command(&mut reader, &query, None).await.ok()?;
        Some((options, qemu))
    };
    let (options, qemu) = timeout(QMP_TIMEOUT, ask).await.ok()??;
    let gl = options.get("gl").and_then(Value::as_str)?;
    if gl == "off" {
        return None;
    }
    let named = options.get("rendernode").and_then(Value::as_str);
    let named = named.map(PathBuf::from);
    let look = move || match named {
        // It may be named by a link of `/dev/dri/by-path`.
        Some(named) => std::fs::canonicalize(named).ok(),
        None => held_node(Path::new(&format!("/proc/{}/fd", qemu?))),
    };
    let node = tokio::task::spawn_blocking(look).await.ok()??;
    is_render_node(&node).then_some(node)
}

/// The one render node among the descriptors of `directory`, which takes the rights of the
/// process they belong to.
fn held_node(directory: &Path) -> Option<PathBuf> {
    let links = std::fs::read_dir(directory).ok()?.flatten();
    let mut nodes = links
        .filter_map(|link| std::fs::read_link(link.path()).ok())
        .filter(|target| is_render_node(target));
    let first = nodes.next()?;
    nodes.all(|other| other == first).then_some(first)
}

/// Whether `path` is a render node's by its name, which is all of it: it goes into settings that a
/// shell may read.
fn is_render_node(path: &Path) -> bool {
    let number = path
        .to_str()
        .and_then(|path| path.strip_prefix("/dev/dri/renderD"));
    number.is_some_and(|number| {
        !number.is_empty() && number.bytes().all(|digit| digit.is_ascii_digit())
    })
}

/// Runs `command`, one that takes no arguments, on the QEMU at `path`.
///
/// # Errors
///
/// Connecting to `path`, negotiating QMP capabilities, or the command itself may fail or time out.
pub async fn run_command(path: &Path, command: &str) -> Result<(), String> {
    let run = async {
        let stream = UnixStream::connect(path)
            .await
            .map_err(|error| format!("QMP connect {}: {error}", path.display()))?;
        let mut reader = BufReader::new(stream);
        let greeting = read_json_line(&mut reader).await?;
        if greeting.get("QMP").is_none() {
            return Err("unexpected QMP greeting banner".to_owned());
        }
        send_command(&mut reader, &json!({ "execute": "qmp_capabilities" }), None).await?;
        send_command(&mut reader, &json!({ "execute": command }), None).await?;
        Ok(())
    };
    timeout(QMP_TIMEOUT, run)
        .await
        .map_err(|_| format!("QMP {command} timed out"))?
}

/// Performs the QMP `getfd` + `add_client("@dbus-display")` handover over an established QMP
/// socket, returning the local end of the new P2P D-Bus socket pair.
///
/// # Errors
///
/// Returns an error if the peer does not send a QMP greeting, rejects `qmp_capabilities`,
/// `getfd`, or `add_client`, or times out.
pub async fn open_dbus_p2p_over(stream: UnixStream) -> Result<StdUnixStream, String> {
    let (local, peer) =
        StdUnixStream::pair().map_err(|error| format!("create P2P D-Bus socket pair: {error}"))?;
    let mut reader = BufReader::new(stream);
    timeout(QMP_TIMEOUT, async {
        let greeting = read_json_line(&mut reader).await?;
        if greeting.get("QMP").is_none() {
            return Err("unexpected QMP greeting banner".to_owned());
        }
        send_command(&mut reader, &json!({ "execute": "qmp_capabilities" }), None).await?;
        send_command(
            &mut reader,
            &json!({ "execute": "getfd", "arguments": { "fdname": FD_NAME } }),
            Some(peer.as_fd()),
        )
        .await?;
        send_command(
            &mut reader,
            &json!({
                "execute": "add_client",
                "arguments": {
                    "protocol": QMP_DBUS_DISPLAY_PROTOCOL,
                    "fdname": FD_NAME,
                    "skipauth": false
                }
            }),
            None,
        )
        .await?;
        Ok::<(), String>(())
    })
    .await
    .map_err(|_| "QMP @dbus-display handover timed out".to_owned())??;
    drop(peer);
    Ok(local)
}

async fn send_command(
    reader: &mut BufReader<UnixStream>,
    command: &Value,
    fd: Option<BorrowedFd<'_>>,
) -> Result<Value, String> {
    let mut payload =
        serde_json::to_vec(command).map_err(|error| format!("encode QMP command: {error}"))?;
    payload.push(b'\n');
    if let Some(fd) = fd {
        send_with_fd(reader.get_ref(), &payload, fd).await?;
    } else {
        reader
            .get_mut()
            .write_all(&payload)
            .await
            .map_err(|error| format!("write QMP command: {error}"))?;
    }
    for _ in 0..MAX_SKIPPED_EVENTS {
        let reply = read_json_line(reader).await?;
        if reply.get("event").is_some() {
            continue;
        }
        if let Some(error) = reply.get("error") {
            let class = error
                .get("class")
                .and_then(Value::as_str)
                .unwrap_or("GenericError");
            let desc = error
                .get("desc")
                .and_then(Value::as_str)
                .unwrap_or("unknown QMP error");
            return Err(format!("QMP {class}: {desc}"));
        }
        if let Some(value) = reply.get("return") {
            return Ok(value.clone());
        }
        return Err(format!("unexpected QMP response: {reply}"));
    }
    Err("too many QMP events before command reply".to_owned())
}

async fn send_with_fd(
    stream: &UnixStream,
    payload: &[u8],
    fd: BorrowedFd<'_>,
) -> Result<(), String> {
    let mut offset = 0;
    let mut fd_sent = false;
    while offset < payload.len() {
        let chunk = &payload[offset..];
        let written = stream
            .async_io(Interest::WRITABLE, || {
                if !fd_sent {
                    let fds = [fd];
                    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
                    let mut control = SendAncillaryBuffer::new(&mut space);
                    if !control.push(SendAncillaryMessage::ScmRights(&fds)) {
                        return Err(std::io::Error::other("ancillary buffer too small"));
                    }
                    let iov = [IoSlice::new(chunk)];
                    sendmsg(stream.as_fd(), &iov, &mut control, SendFlags::empty())
                        .map_err(std::io::Error::from)
                } else {
                    stream.try_write(chunk)
                }
            })
            .await
            .map_err(|error| format!("send QMP getfd payload: {error}"))?;
        if written == 0 {
            return Err("QMP socket closed during getfd".to_owned());
        }
        fd_sent = true;
        offset += written;
    }
    Ok(())
}

async fn read_json_line(reader: &mut BufReader<UnixStream>) -> Result<Value, String> {
    let mut line = Vec::new();
    let mut read = 0;
    loop {
        let available = reader
            .fill_buf()
            .await
            .map_err(|error| format!("read QMP reply: {error}"))?;
        if available.is_empty() {
            return Err("QMP socket closed unexpectedly".to_owned());
        }
        let newline = available.iter().position(|&byte| byte == b'\n');
        let take = newline.map_or(available.len(), |index| index + 1);
        read += take;
        if read > MAX_LINE_BYTES {
            return Err("QMP reply line exceeds limit".to_owned());
        }
        line.extend_from_slice(&available[..take]);
        reader.consume(take);
        if newline.is_some() {
            break;
        }
    }
    serde_json::from_slice(&line).map_err(|error| format!("parse QMP reply: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustix::net::{RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, recvmsg};
    use std::io::IoSliceMut;
    use std::os::fd::OwnedFd;

    fn recv_with_fd(stream: &StdUnixStream) -> (String, Option<OwnedFd>) {
        let mut buf = [0_u8; 4096];
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(4))];
        let mut control = RecvAncillaryBuffer::new(&mut space);
        let mut iov = [IoSliceMut::new(&mut buf)];
        let msg = recvmsg(stream.as_fd(), &mut iov, &mut control, RecvFlags::empty()).unwrap();
        let mut received = None;
        for cmsg in control.drain() {
            if let RecvAncillaryMessage::ScmRights(fds) = cmsg {
                received = fds.into_iter().next();
            }
        }
        let text = String::from_utf8(buf[..msg.bytes].to_vec()).unwrap();
        (text, received)
    }

    #[tokio::test]
    async fn a_display_without_a_gpu_or_with_another_device_names_none() {
        use std::io::Write;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("qmp.sock");
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        for options in [
            r#""gl":"on","rendernode":"/dev/null""#,
            r#""gl":"on","rendernode":"/nowhere'; id; '""#,
            r#""gl":"off","rendernode":"/dev/dri/renderD128""#,
            r#""rendernode":"/dev/dri/renderD128""#,
        ] {
            let listener = listener.try_clone().unwrap();
            let server = std::thread::spawn(move || {
                let (mut client, _) = listener.accept().unwrap();
                client.write_all(b"{\"QMP\":{}}\n").unwrap();
                recv_with_fd(&client);
                client.write_all(b"{\"return\":{}}\n").unwrap();
                assert!(recv_with_fd(&client).0.contains("query-display-options"));
                writeln!(client, "{{\"return\":{{\"type\":\"dbus\",{options}}}}}").unwrap();
            });
            assert_eq!(render_node(&path).await, None, "{options}");
            server.join().unwrap();
        }
    }

    #[test]
    fn a_process_that_holds_one_render_node_draws_on_it() {
        let directory = tempfile::tempdir().unwrap();
        let hold = |name: &str, target: &str| {
            std::os::unix::fs::symlink(target, directory.path().join(name)).unwrap();
        };
        hold("0", "/dev/null");
        hold("1", "socket:[1]");
        assert_eq!(held_node(directory.path()), None);
        hold("2", "/dev/dri/renderD129");
        hold("3", "/dev/dri/renderD129");
        let held = held_node(directory.path());
        assert_eq!(held.as_deref(), Some(Path::new("/dev/dri/renderD129")));
        hold("4", "/dev/dri/renderD128");
        assert_eq!(held_node(directory.path()), None, "either may be it");
    }

    #[test]
    fn only_a_render_nodes_own_path_is_one() {
        assert!(is_render_node(Path::new("/dev/dri/renderD128")));
        for other in [
            "/dev/dri/renderD",
            "/dev/dri/card0",
            "/dev/dri/renderD128'; id; '",
            "/tmp/dev/dri/renderD128",
        ] {
            assert!(!is_render_node(Path::new(other)), "{other}");
        }
    }

    #[tokio::test]
    async fn a_command_runs_after_the_greeting_and_says_when_it_is_refused() {
        use std::io::Write;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("qmp.sock");
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let server = std::thread::spawn(move || {
            let mut asked = Vec::new();
            for reply in ["{\"return\":{}}\n", "{\"error\":{\"desc\":\"no\"}}\n"] {
                let (mut client, _) = listener.accept().unwrap();
                client.write_all(b"{\"QMP\":{}}\n").unwrap();
                recv_with_fd(&client);
                client.write_all(b"{\"return\":{}}\n").unwrap();
                let command: Value = serde_json::from_str(recv_with_fd(&client).0.trim()).unwrap();
                asked.push(command["execute"].clone());
                client.write_all(reply.as_bytes()).unwrap();
            }
            asked
        });
        assert_eq!(run_command(&path, "system_reset").await, Ok(()));
        let refused = run_command(&path, "system_powerdown").await;
        assert_eq!(refused, Err("QMP GenericError: no".to_owned()));
        assert_eq!(server.join().unwrap(), ["system_reset", "system_powerdown"]);
    }

    #[tokio::test]
    async fn qmp_handover_sends_capabilities_getfd_and_add_client() {
        let (client_std, server_std) = StdUnixStream::pair().unwrap();
        client_std.set_nonblocking(true).unwrap();
        let client = UnixStream::from_std(client_std).unwrap();

        let server = std::thread::spawn(move || {
            use std::io::Write;
            let mut server = server_std;
            server
                .write_all(b"{\"QMP\":{\"version\":{\"qemu\":{\"major\":10}}}}\r\n")
                .unwrap();

            let (caps, _) = recv_with_fd(&server);
            let caps: Value = serde_json::from_str(caps.trim()).unwrap();
            assert_eq!(caps["execute"], "qmp_capabilities");
            server
                .write_all(b"{\"event\":\"STOP\"}\r\n{\"return\":{}}\r\n")
                .unwrap();

            let (getfd, fd) = recv_with_fd(&server);
            let getfd: Value = serde_json::from_str(getfd.trim()).unwrap();
            assert_eq!(getfd["execute"], "getfd");
            assert_eq!(getfd["arguments"]["fdname"], FD_NAME);
            let received_fd = fd.expect("getfd must carry SCM_RIGHTS fd");
            server.write_all(b"{\"return\":{}}\r\n").unwrap();

            let (add, _) = recv_with_fd(&server);
            let add: Value = serde_json::from_str(add.trim()).unwrap();
            assert_eq!(add["execute"], "add_client");
            assert_eq!(add["arguments"]["protocol"], QMP_DBUS_DISPLAY_PROTOCOL);
            assert_eq!(add["arguments"]["fdname"], FD_NAME);
            server.write_all(b"{\"return\":{}}\r\n").unwrap();

            let mut peer = StdUnixStream::from(received_fd);
            peer.write_all(b"ok").unwrap();
        });

        let mut p2p = open_dbus_p2p_over(client).await.unwrap();
        server.join().unwrap();
        let mut reply = [0_u8; 2];
        std::io::Read::read_exact(&mut p2p, &mut reply).unwrap();
        assert_eq!(&reply, b"ok");
    }
}
