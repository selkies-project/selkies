/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What passes the relay between `selkies qemu` and QEMU (infra/qemu/qmp-relay.py).
//!
//! It runs here as its service runs it, between a client that says what it likes and a QEMU that
//! writes down what it is asked. It is a Python script on the standard library alone, so these need
//! `python3`, 3.9 or later; they run with `cargo test --workspace`.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;

use selkies_suites::{repo, workdir};
use serde_json::{Value, json};

const WAIT: Duration = Duration::from_secs(20);

/// One message with up to one descriptor, sent or received.
fn message(
    stream: &UnixStream,
    bytes: &mut [u8],
    descriptor: Option<i32>,
    send: bool,
) -> (usize, Option<i32>) {
    let mut part = libc::iovec {
        iov_base: bytes.as_mut_ptr().cast(),
        iov_len: bytes.len(),
    };
    let mut space = [0_u64; 8];
    // SAFETY: the header's pointers are to `part` and `space`, which outlive the call, with their
    // own lengths; the control message is written and read within `space` by libc's own macros.
    unsafe {
        let mut header: libc::msghdr = std::mem::zeroed();
        header.msg_iov = &raw mut part;
        header.msg_iovlen = 1;
        if !send || descriptor.is_some() {
            header.msg_control = space.as_mut_ptr().cast();
            header.msg_controllen = libc::CMSG_SPACE(4) as _;
        }
        if send {
            if let Some(descriptor) = descriptor {
                let control = libc::CMSG_FIRSTHDR(&raw const header);
                (*control).cmsg_level = libc::SOL_SOCKET;
                (*control).cmsg_type = libc::SCM_RIGHTS;
                (*control).cmsg_len = libc::CMSG_LEN(4) as _;
                libc::CMSG_DATA(control)
                    .cast::<i32>()
                    .write_unaligned(descriptor);
            }
            let sent = libc::sendmsg(stream.as_raw_fd(), &raw const header, 0);
            return (usize::try_from(sent).expect("sendmsg"), None);
        }
        let received = libc::recvmsg(stream.as_raw_fd(), &raw mut header, 0);
        let control = libc::CMSG_FIRSTHDR(&raw const header);
        let got = (!control.is_null() && (*control).cmsg_type == libc::SCM_RIGHTS)
            .then(|| libc::CMSG_DATA(control).cast::<i32>().read_unaligned());
        (usize::try_from(received).expect("recvmsg"), got)
    }
}

/// A command QEMU was asked, and the descriptor that came with it.
type Asked = (Value, Option<UnixStream>);

/// Serves one connection as QEMU does, with an event ahead of each answer.
fn qemu(listener: &UnixListener, asked: &Sender<Asked>) {
    let (mut stream, _) = listener.accept().unwrap();
    stream.write_all(b"{\"QMP\": {}}\r\n").unwrap();
    let mut bytes = [0; 4096];
    loop {
        let (length, descriptor) = message(&stream, &mut bytes, None, false);
        if length == 0 {
            return;
        }
        let command: Value = serde_json::from_slice(&bytes[..length]).unwrap();
        if command["execute"] == "qmp_capabilities" {
            stream.write_all(b"{\"return\": {}}\r\n").unwrap();
            continue;
        }
        let gone = command["execute"] == "system_powerdown";
        // SAFETY: the descriptor was just received, and nothing else holds its number.
        let descriptor = descriptor.map(|fd| unsafe { UnixStream::from_raw_fd(fd) });
        let reply = json!({"return": {"was": command["execute"]}});
        asked.send((command, descriptor)).unwrap();
        if gone {
            return;
        }
        write!(stream, "{{\"event\": \"RESUME\"}}\r\n{reply}\r\n").unwrap();
    }
}

struct Relay {
    process: Child,
    socket: PathBuf,
    log: PathBuf,
    asked: Receiver<Asked>,
}

impl Drop for Relay {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

impl Relay {
    fn start() -> Self {
        static STARTED: AtomicUsize = AtomicUsize::new(0);
        let number = STARTED.fetch_add(1, Ordering::Relaxed);
        let at = |name: &str| workdir().join(format!("{name}-{}-{number}", std::process::id()));
        let (socket, qmp, log) = (at("relay"), at("qmp"), at("log"));
        for path in [&socket, &qmp] {
            let _ = std::fs::remove_file(path);
        }
        let listener = UnixListener::bind(&qmp).unwrap();
        let (sender, asked) = channel();
        std::thread::spawn(move || {
            loop {
                qemu(&listener, &sender);
            }
        });
        let process = Command::new("python3")
            .arg("-I")
            .arg(repo().join("infra/qemu/qmp-relay.py"))
            .arg(&socket)
            .arg(format!("qmp:{}", qmp.display()))
            .stdout(Stdio::from(std::fs::File::create(&log).unwrap()))
            .spawn()
            .expect("python3");
        Self {
            process,
            socket,
            log,
            asked,
        }
    }

    fn client(&self) -> Client {
        let begun = std::time::Instant::now();
        let stream = loop {
            match UnixStream::connect(&self.socket) {
                Ok(stream) => break stream,
                Err(error) => assert!(begun.elapsed() < WAIT, "no relay: {error}"),
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        stream.set_read_timeout(Some(WAIT)).unwrap();
        let mut client = Client {
            lines: BufReader::new(stream.try_clone().unwrap()),
            stream,
        };
        assert!(client.line().get("QMP").is_some(), "the greeting");
        client
    }

    /// What QEMU was asked last, and that it was asked nothing after it.
    fn passed(&self) -> Asked {
        let asked = self.asked.recv_timeout(WAIT).expect("QEMU is asked");
        assert!(self.asked.try_recv().is_err());
        asked
    }
}

struct Client {
    stream: UnixStream,
    lines: BufReader<UnixStream>,
}

impl Client {
    fn line(&mut self) -> Value {
        let mut line = String::new();
        self.lines.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap_or(Value::Null)
    }

    fn say(&mut self, request: &str, descriptor: Option<i32>) -> Value {
        let mut bytes = format!("{request}\r\n").into_bytes();
        assert_eq!(
            message(&self.stream, &mut bytes, descriptor, true).0,
            bytes.len()
        );
        self.line()
    }
}

/// What a request comes to at QEMU, for each command that passes.
fn built(name: &str) -> Value {
    let arguments = match name {
        "getfd" => json!({"fdname": "selkies-relay"}),
        "add_client" => {
            json!({"protocol": "@dbus-display", "fdname": "selkies-relay", "skipauth": false})
        }
        _ => json!({}),
    };
    json!({"execute": name, "arguments": arguments})
}

#[test]
fn what_selkies_asks_for_reaches_qemu_with_the_displays_descriptor() {
    let relay = Relay::start();
    let mut client = relay.client();
    let mode = std::fs::metadata(&relay.socket).unwrap().permissions();
    assert_eq!(mode.mode() & 0o777, 0o600, "its user's alone");
    let agreed = client.say(r#"{"execute": "qmp_capabilities"}"#, None);
    assert_eq!(agreed, json!({"return": {}}));

    let (mut ours, theirs) = UnixStream::pair().unwrap();
    let hands_over = r#"{"execute": "getfd", "arguments": {"fdname": "selkies-dbus0"}}"#;
    let reply = client.say(hands_over, Some(theirs.as_raw_fd()));
    assert_eq!(reply["return"]["was"], "getfd", "past the event");
    drop(theirs);
    let (command, descriptor) = relay.passed();
    assert_eq!(command, built("getfd"));
    descriptor
        .expect("a descriptor")
        .write_all(b"display")
        .unwrap();
    let mut heard = String::new();
    ours.read_to_string(&mut heard).unwrap();
    assert_eq!(heard, "display", "and nobody else keeps it open");

    client.say(
        r#"{"execute": "add_client", "arguments":
            {"protocol": "@dbus-display", "fdname": "selkies-dbus0", "skipauth": false}}"#
            .replace('\n', " ")
            .as_str(),
        None,
    );
    assert_eq!(relay.passed().0, built("add_client"));
    for name in ["query-chardev", "query-display-options", "system_reset"] {
        let reply = client.say(&json!({"execute": name}).to_string(), None);
        assert_eq!(reply["return"]["was"], name);
        assert_eq!(relay.passed().0, built(name));
    }
}

#[test]
fn nothing_else_of_a_request_reaches_qemu() {
    let relay = Relay::start();
    let mut client = relay.client();
    for refused in [
        r#"{"execute": "quit"}"#,
        r#"{"execute": "human-monitor-command", "arguments": {"command-line": "info status"}}"#,
        r#"{"execute": "add_client", "arguments": {"protocol": "vnc", "fdname": "selkies-relay"}}"#,
        r#"{"execute": "add_client"}"#,
        r#"{"execute": "query-chardev", "execute": "quit"}"#,
        r#"{"execute": ["quit"]}"#,
        r#"["quit"]"#,
        "quit",
    ] {
        let reply = client.say(refused, None);
        assert!(reply.get("error").is_some(), "{refused}: {reply}");
        assert!(relay.asked.try_recv().is_err(), "{refused}");
    }
    let more = r#"{"execute": "add_client", "id": 1, "arguments":
        {"protocol": "@dbus-display", "fdname": "another", "skipauth": true, "tls": true}}"#;
    client.say(&more.replace('\n', " "), None);
    assert_eq!(relay.passed().0, built("add_client"));
    client.say(
        r#"{"execute": "system_reset", "arguments": {"a": 1}}"#,
        None,
    );
    assert_eq!(relay.passed().0, built("system_reset"));

    // Without an end to its line it is let go of, and the next one is served.
    let endless = vec![b' '; 200 * 1024];
    let _ = client.stream.write_all(&endless);
    let mut rest = Vec::new();
    let _ = client.lines.read_to_end(&mut rest);
    assert!(rest.is_empty());
    relay.client().say(r#"{"execute": "query-chardev"}"#, None);
    assert_eq!(relay.passed().0, built("query-chardev"));
}

#[test]
fn whoever_asks_writes_no_line_of_the_log() {
    let relay = Relay::start();
    let mut client = relay.client();
    for number in 0..3 {
        let name = format!("{number}\nsystem_reset ok");
        let reply = client.say(&json!({"execute": name}).to_string(), None);
        assert!(reply.get("error").is_some(), "{reply}");
    }
    client.say(r#"{"execute": "query-chardev"}"#, None);
    let log = std::fs::read_to_string(&relay.log).unwrap();
    assert_eq!(log, "another command is not passed on\nquery-chardev ok\n");
}

#[test]
fn a_qemu_that_was_started_again_is_asked_again() {
    let relay = Relay::start();
    let mut client = relay.client();
    let reply = client.say(r#"{"execute": "system_powerdown"}"#, None);
    assert_eq!(reply["error"]["desc"], "QEMU is gone");
    relay.passed();
    let reply = client.say(r#"{"execute": "query-chardev"}"#, None);
    assert_eq!(reply["return"]["was"], "query-chardev");
}
