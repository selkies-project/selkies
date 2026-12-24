/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! An application under the input interposer with no kernel /dev/uinput still creates virtual
//! input devices: its open("/dev/uinput"), the UI_* setup ioctls and the event writes are served
//! in userspace, the created device appears as a /dev/input/eventN backed by a socket, and a
//! sibling process reads it as an ordinary evdev device. On a host with a writable /dev/uinput
//! the path is not taken: the kernel node is opened for real.
//!
//! - create: one process builds a device, another opens the node and checks its EVIOCG*
//!   identity and that the event stream arrives byte for byte.
//! - udev: a gamepad-capable device is discovered through fake-udev with its ID_INPUT_JOYSTICK
//!   class, and vanishes once its creator exits.
//! - tablet: a device with a pen is a tablet there, not a joystick, and is found by its number.
//! - reused: a program that scanned a number's first device sees the one that has the number now.
//! - claim: a node's descriptor is in place before its socket appears, which is what fake-udev
//!   announces a device by, and creators that start together each get a node of their own.
//! - plug: a device is opened by a watcher of /dev/input the moment its node appears.
//! - churn: a device withdrawn while readers connect to it goes, its creator not held up.
//!
//! These need only a C compiler, make and libudev's headers, so they run with `cargo test
//! --workspace`.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::{FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use selkies_suites::server::run_within;
use selkies_suites::{Checks, repo, workdir};

fn scratch(name: &str) -> PathBuf {
    let dir = workdir().join(format!("uinput-interposer-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("the scratch directory");
    dir
}

/// Compiles with the C compiler, failing the test with the compiler's errors.
fn cc(args: &[&str]) {
    let ran = run_within(Command::new("cc").args(args), Duration::from_secs(120))
        .unwrap_or_else(|e| panic!("cc {args:?}: {e}"));
    assert!(ran.status.success(), "cc {args:?} failed: {}", ran.stderr);
}

fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// The interposer and the device tool (tests/tools/uinput_create_consume.c), built into `dir`.
fn build(dir: &Path) -> (PathBuf, PathBuf) {
    let lib = dir.join("selkies_input_interposer.so");
    cc(&[
        "-O2",
        "-shared",
        "-fPIC",
        "-o",
        &text(&lib),
        &text(&repo().join("addons/input-interposer/input_interposer.c")),
        "-ldl",
        "-pthread",
    ]);
    let tool = dir.join("uinput_create_consume");
    cc(&[
        "-O2",
        "-o",
        &text(&tool),
        &text(&repo().join("tests/tools/uinput_create_consume.c")),
    ]);
    (lib, tool)
}

/// fake-udev and the scanner that lists what it enumerates, built into `dir`.
fn build_udev(dir: &Path) -> (PathBuf, PathBuf) {
    let src = dir.join("fake-udev");
    std::fs::create_dir_all(&src).expect("the build directory");
    for entry in std::fs::read_dir(repo().join("addons/fake-udev")).expect("addons/fake-udev") {
        let path = entry.expect("an entry").path();
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if path.is_file() && !name.ends_with(".o") && !name.contains(".so") {
            std::fs::copy(&path, src.join(&name)).expect("a source file");
        }
    }
    let make = run_within(
        Command::new("make")
            .args(["-s", "-C"])
            .arg(&src)
            .arg("libudev.so.1"),
        Duration::from_secs(180),
    )
    .expect("make ran");
    assert!(
        make.status.success(),
        "fake-udev did not build: {}",
        make.stderr
    );
    let scan = dir.join("udevscan");
    cc(&[
        "-O2",
        "-o",
        &text(&scan),
        &text(&repo().join("tests/tools/gamepad/udevscan.c")),
        "-ludev",
    ]);
    (src.join("libudev.so.1"), scan)
}

#[test]
fn a_device_created_in_one_process_is_read_in_another() {
    let mut checks = Checks::new("uinput-interposer");
    let work = scratch("create");
    let (lib, tool) = build(&work);
    let sockets = work.join("create");
    std::fs::create_dir_all(&sockets).expect("the socket directory");
    let ran = run_within(
        Command::new(&tool)
            .env_remove("SDL_JOYSTICK_DEVICE")
            .env("LD_PRELOAD", &lib)
            .env("SELKIES_JS_SOCKET_PATH", &sockets),
        Duration::from_secs(60),
    );
    let (line, err) = match ran {
        Ok(ran) => (
            ran.stdout.trim().to_owned(),
            ran.stderr.trim().replace('\n', " ; "),
        ),
        Err(e) => (String::new(), e),
    };
    checks.check(
        "create-consume-round-trip",
        line.starts_with("PASS"),
        format!("{line} | {err}"),
    );
    let _ = std::fs::remove_dir_all(&work);
    checks.finish("");
}

/// What happens to the names in a directory, in order, as `(mask, name)`.
struct Watch(OwnedFd);

impl Watch {
    fn new(dir: &Path) -> Self {
        let dir = std::ffi::CString::new(text(dir)).expect("a path without NUL");
        // SAFETY: plain system calls on a fresh descriptor and a live C string.
        let fd = unsafe {
            let fd = libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC);
            assert!(fd >= 0, "inotify");
            let mask = libc::IN_CREATE | libc::IN_MOVED_TO;
            assert!(libc::inotify_add_watch(fd, dir.as_ptr(), mask) >= 0);
            OwnedFd::from_raw_fd(fd)
        };
        Self(fd)
    }

    fn names(&self) -> Vec<String> {
        let (mut names, mut buf) = (Vec::new(), [0u8; 8192]);
        let mut file = std::fs::File::from(self.0.try_clone().expect("a second descriptor"));
        while let Ok(n) = file.read(&mut buf) {
            let mut at = 0;
            // struct inotify_event: wd, mask, cookie, len, then len bytes of name.
            while at + 16 <= n {
                let len =
                    u32::from_ne_bytes([buf[at + 12], buf[at + 13], buf[at + 14], buf[at + 15]]);
                let end = at + 16 + len as usize;
                let name = String::from_utf8_lossy(&buf[at + 16..end]);
                names.push(name.trim_end_matches('\0').to_owned());
                at = end;
            }
        }
        names
    }
}

#[test]
fn a_node_is_claimed_whole_and_once() {
    let mut checks = Checks::new("uinput-interposer");
    let work = scratch("claim");
    let (lib, tool) = build(&work);
    let sockets = work.join("claim");
    std::fs::create_dir_all(&sockets).expect("the socket directory");
    let watch = Watch::new(&sockets);
    let mut creators: Vec<Child> = (0..8)
        .map(|_| {
            Command::new(&tool)
                .arg("hold")
                .env_remove("SDL_JOYSTICK_DEVICE")
                .env("LD_PRELOAD", &lib)
                .env("SELKIES_JS_SOCKET_PATH", &sockets)
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .expect("a device's creator")
        })
        .collect();
    let mut nodes: Vec<String> = creators
        .iter_mut()
        .map(|creator| {
            let mut line = String::new();
            let stdout = creator.stdout.as_mut().expect("its stdout");
            let _ = BufReader::new(stdout).read_line(&mut line);
            line.trim().to_owned()
        })
        .collect();
    let names = watch.names();
    for creator in &mut creators {
        let _ = creator.kill();
        let _ = creator.wait();
    }
    nodes.sort();
    nodes.dedup();
    checks.check(
        "each creator has a node of its own",
        nodes.len() == 8 && nodes.iter().all(|n| n.starts_with("event")),
        format!("{nodes:?}"),
    );
    let at = |name: String| names.iter().position(|n| *n == name);
    let late: Vec<&String> = nodes
        .iter()
        .filter(|n| {
            let (desc, sock) = (
                at(format!("selkies_{n}.desc")),
                at(format!("selkies_{n}.sock")),
            );
            desc.is_none() || sock.is_none() || desc > sock
        })
        .collect();
    checks.check(
        "its descriptor is there before its socket",
        late.is_empty(),
        format!("late: {late:?} of {names:?}"),
    );
    let _ = std::fs::remove_dir_all(&work);
    checks.finish("");
}

/// What the tool's `mode` prints under the interposer, its errors after it.
fn run_mode(name: &str, mode: &str) -> String {
    let work = scratch(name);
    let (lib, tool) = build(&work);
    let sockets = work.join("sockets");
    std::fs::create_dir_all(&sockets).expect("the socket directory");
    let ran = run_within(
        Command::new(&tool)
            .arg(mode)
            .env_remove("SDL_JOYSTICK_DEVICE")
            .env("LD_PRELOAD", &lib)
            .env("SELKIES_JS_SOCKET_PATH", &sockets),
        Duration::from_secs(60),
    );
    let _ = std::fs::remove_dir_all(&work);
    match ran {
        Ok(ran) => format!("{} | {}", ran.stdout.trim(), ran.stderr.trim()),
        Err(e) => e,
    }
}

#[test]
fn a_device_withdrawn_as_readers_connect_goes() {
    let mut checks = Checks::new("uinput-interposer");
    let said = run_mode("churn", "churn");
    checks.check("every teardown ends", said.starts_with("PASS"), said);
    checks.finish("");
}

#[test]
fn a_device_is_opened_as_its_node_appears() {
    let mut checks = Checks::new("uinput-interposer");
    let said = run_mode("plug", "plug");
    checks.check(
        "no plugged device is missed",
        said.starts_with("PASS"),
        said,
    );
    checks.finish("");
}

#[test]
fn a_stopped_creators_lock_holds_nobody_up() {
    let mut checks = Checks::new("uinput-interposer");
    let work = scratch("stopped");
    let (lib, tool) = build(&work);
    let sockets = work.join("stopped");
    std::fs::create_dir_all(&sockets).expect("the socket directory");
    let held = std::fs::File::open(&sockets).expect("the socket directory");
    held.lock().expect("its lock");
    let mut creator = Command::new(&tool)
        .arg("hold")
        .env_remove("SDL_JOYSTICK_DEVICE")
        .env("LD_PRELOAD", &lib)
        .env("SELKIES_JS_SOCKET_PATH", &sockets)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("a device's creator");
    let socket_there = || {
        std::fs::read_dir(&sockets)
            .expect("the socket directory")
            .flatten()
            .any(|e| e.file_name().to_string_lossy().ends_with(".sock"))
    };
    let start = std::time::Instant::now();
    while !socket_there() && start.elapsed() < Duration::from_secs(10) {
        std::thread::sleep(Duration::from_millis(50));
    }
    let made = socket_there();
    let _ = creator.kill();
    let _ = creator.wait();
    let _ = std::fs::remove_dir_all(&work);
    checks.check(
        "a device is made though another process keeps the lock",
        made,
        format!("after {:?}", start.elapsed()),
    );
    checks.finish("");
}

/// What the scanner lists through fake-udev for the devices served from `sockets`.
fn scan(scanner: &Path, fake: &Path, sockets: &Path) -> String {
    run_within(
        Command::new(scanner)
            .arg("input")
            .env_remove("SDL_JOYSTICK_DEVICE")
            .env("LD_PRELOAD", fake)
            .env("SELKIES_JS_SOCKET_PATH", sockets)
            .env("SELKIES_REAL_LIBUDEV", "none"),
        Duration::from_secs(30),
    )
    .map(|ran| ran.stdout)
    .unwrap_or_default()
}

#[test]
fn a_created_tablet_is_enumerated_as_one_and_found_by_its_number() {
    let mut checks = Checks::new("uinput-interposer");
    let work = scratch("tablet");
    let (lib, tool) = build(&work);
    let (fake, scanner) = build_udev(&work);
    let sockets = work.join("tablet");
    std::fs::create_dir_all(&sockets).expect("the socket directory");
    let mut hold = Command::new(&tool)
        .args(["hold", "tablet"])
        .env_remove("SDL_JOYSTICK_DEVICE")
        .env("LD_PRELOAD", &lib)
        .env("SELKIES_JS_SOCKET_PATH", &sockets)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("the device's creator");
    let mut node = String::new();
    let _ = BufReader::new(hold.stdout.as_mut().expect("its stdout")).read_line(&mut node);
    let listed = scan(&scanner, &fake, &sockets);
    let _ = hold.kill();
    let _ = hold.wait();
    let node = format!("/dev/input/{}", node.trim());
    let says = |what: &str| {
        listed
            .lines()
            .any(|line| line.trim() == format!("{what}: {node}"))
    };
    checks.check(
        "fake-udev calls it a tablet",
        says("tablet") && !says("joystick"),
        &listed,
    );
    checks.check(
        "and finds it by its device number",
        listed.contains(&node) && !says("lost"),
        &listed,
    );
    let _ = std::fs::remove_dir_all(&work);
    checks.finish("");
}

/// A device's creator holding it, and the node it was given.
fn hold(tool: &Path, lib: &Path, sockets: &Path, args: &[&str]) -> (Child, String) {
    let mut creator = Command::new(tool)
        .arg("hold")
        .args(args)
        .env_remove("SDL_JOYSTICK_DEVICE")
        .env("LD_PRELOAD", lib)
        .env("SELKIES_JS_SOCKET_PATH", sockets)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("a device's creator");
    let mut node = String::new();
    let _ = BufReader::new(creator.stdout.as_mut().expect("its stdout")).read_line(&mut node);
    (creator, format!("/dev/input/{}", node.trim()))
}

#[test]
fn a_reused_number_is_the_device_that_holds_it_now() {
    let mut checks = Checks::new("uinput-interposer");
    let work = scratch("reused");
    let (lib, tool) = build(&work);
    let (fake, scanner) = build_udev(&work);
    let sockets = work.join("reused");
    std::fs::create_dir_all(&sockets).expect("the socket directory");
    let (mut pad, first) = hold(&tool, &lib, &sockets, &[]);
    let mut scanning = Command::new(&scanner)
        .args(["input", "again"])
        .env_remove("SDL_JOYSTICK_DEVICE")
        .env("LD_PRELOAD", &fake)
        .env("SELKIES_JS_SOCKET_PATH", &sockets)
        .env("SELKIES_REAL_LIBUDEV", "none")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("the scanner");
    let mut lines = BufReader::new(scanning.stdout.take().expect("its stdout")).lines();
    let mut listing = || -> String {
        let mut text = String::new();
        for line in lines.by_ref().map_while(Result::ok) {
            let last = line.starts_with("RESULT");
            text.push_str(&line);
            text.push('\n');
            if last {
                break;
            }
        }
        text
    };
    let before = listing();
    let _ = pad.kill();
    let _ = pad.wait();
    let (mut tablet, second) = hold(&tool, &lib, &sockets, &["tablet"]);
    let mut stdin = scanning.stdin.take().expect("its stdin");
    let _ = stdin.write_all(b"\n");
    let after = listing();
    drop(stdin);
    let _ = tablet.kill();
    let _ = tablet.wait();
    let _ = scanning.wait();
    checks.check(
        "the number is a gamepad's, then a tablet's",
        first == second && before.contains(&format!("joystick: {first}")),
        format!("{first} {second} {before}"),
    );
    checks.check(
        "a program that saw the gamepad sees the tablet",
        after.contains(&format!("tablet: {second}")) && !after.contains("joystick: "),
        &after,
    );
    let _ = std::fs::remove_dir_all(&work);
    checks.finish("");
}

#[test]
fn a_created_gamepad_is_enumerated_as_a_joystick_until_its_creator_exits() {
    let mut checks = Checks::new("uinput-interposer");
    let work = scratch("udev");
    let (lib, tool) = build(&work);
    let (fake, scanner) = build_udev(&work);
    let sockets = work.join("udev");
    std::fs::create_dir_all(&sockets).expect("the socket directory");
    let mut hold = Command::new(&tool)
        .arg("hold")
        .env_remove("SDL_JOYSTICK_DEVICE")
        .env("LD_PRELOAD", &lib)
        .env("SELKIES_JS_SOCKET_PATH", &sockets)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("the device's creator");
    // The creator prints its node once the device exists; the rest of its output is drained so
    // it never writes into a closed pipe.
    let (said, heard) = std::sync::mpsc::channel();
    let stdout = hold.stdout.take().expect("its stdout");
    std::thread::spawn(move || {
        let mut sent = false;
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if !sent && !line.trim().is_empty() {
                let _ = said.send(line.trim().to_owned());
                sent = true;
            }
        }
    });
    let node = heard
        .recv_timeout(Duration::from_secs(5))
        .unwrap_or_default();

    let listed = scan(&scanner, &fake, &sockets);
    let seen = !node.is_empty() && listed.lines().any(|line| line.contains(&node));
    let joystick = !node.is_empty()
        && listed
            .split_once("joystick:")
            .and_then(|(_, rest)| rest.lines().next())
            .is_some_and(|line| line.contains(&format!("/{node}")));
    checks.check(
        "udev-dynamic-enumeration",
        seen && joystick,
        format!("node={node} listed={seen} joystick={joystick}"),
    );

    // SIGTERM, as an application ends, then a kill if it has not gone within five seconds.
    if let Ok(pid) = libc::pid_t::try_from(hold.id()) {
        // SAFETY: a signal to the child this test started and has not yet reaped.
        unsafe {
            libc::kill(pid, libc::SIGTERM);
        }
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while hold.try_wait().ok().flatten().is_none() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = hold.kill();
    let _ = hold.wait();
    std::thread::sleep(Duration::from_millis(200));
    let gone = scan(&scanner, &fake, &sockets);
    let still = gone.lines().any(|line| line.contains(&node));
    checks.check(
        "udev-node-vanishes-with-creator",
        !node.is_empty() && !still,
        format!("node={node} still_listed={still}"),
    );
    let _ = std::fs::remove_dir_all(&work);
    checks.finish("");
}
