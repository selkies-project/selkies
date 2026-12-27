// SPDX-License-Identifier: MPL-2.0
/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Live `qemu-system-x86_64` integration tests (ignored by default for VM-free CI).
//!
//! Run on a Linux host with `qemu-system-x86_64` and `dbus-daemon` installed via:
//! `cargo test -p selkies-qemu --test live_qemu -- --ignored`

use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use selkies_qemu::config::{Action, Config};
use selkies_qemu::dbus::QemuClient;
use selkies_qemu::dbus::audio::{AudioOut, MICROPHONE_CAPACITY, Microphone};
use selkies_qemu::event::{DisplayEvent, InputEvent, display_channel};
use tokio::sync::{mpsc, watch};

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs qemu-system-x86_64"]
async fn live_qemu_qmp_p2p_delivers_scanouts_and_accepts_input() {
    let dir = tempfile::tempdir().unwrap();
    let qmp_sock = dir.path().join("qmp.sock");
    let _qemu = ChildGuard(
        Command::new("qemu-system-x86_64")
            .args([
                "-machine",
                "q35",
                "-m",
                "128M",
                "-device",
                "virtio-vga",
                "-audiodev",
                "dbus,id=snd0",
                "-display",
                "dbus,p2p=yes,audiodev=snd0",
                "-qmp",
                &format!("unix:{},server=on,wait=off", qmp_sock.display()),
                "-device",
                "intel-hda",
                "-device",
                "hda-duplex,audiodev=snd0",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn qemu-system-x86_64"),
    );

    let Action::Run(config) = Config::parse(
        [
            "--qmp",
            qmp_sock.to_str().unwrap(),
            "--wait",
            "--audio-mode",
            "null",
        ],
        |_| None,
    )
    .unwrap() else {
        panic!("expected runnable config");
    };

    let (display_tx, mut display_rx) = display_channel();
    let (_stop_tx, stop_rx) = watch::channel(false);
    let client = Arc::new(
        tokio::time::timeout(
            Duration::from_secs(10),
            QemuClient::connect(
                &config,
                display_tx,
                AudioOut::new(),
                Microphone::new(MICROPHONE_CAPACITY),
                None,
                stop_rx,
            ),
        )
        .await
        .expect("connect timed out")
        .expect("connect to live QEMU via QMP"),
    );
    assert_eq!(client.consoles(), &[0]);

    let first_frame = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match display_rx.recv().await {
                Some(
                    event @ (DisplayEvent::ScanoutMap { .. }
                    | DisplayEvent::ScanoutInline { .. }
                    | DisplayEvent::ScanoutDmabuf { .. }),
                ) => break event,
                Some(_) => continue,
                None => panic!("display channel closed before scanout"),
            }
        }
    })
    .await
    .expect("timed out waiting for live QEMU scanout");
    assert!(matches!(
        first_frame,
        DisplayEvent::ScanoutMap { console: 0, .. }
            | DisplayEvent::ScanoutInline { console: 0, .. }
            | DisplayEvent::ScanoutDmabuf { console: 0, .. }
    ));

    let (input_tx, input_rx) = mpsc::channel(16);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let input_task = tokio::spawn({
        let client = Arc::clone(&client);
        async move { client.run_input(input_rx, shutdown_rx).await }
    });
    // Send extended key (Up arrow) and wheel detent, then shut down cleanly.
    input_tx
        .send(InputEvent::Key {
            console: 0,
            evdev_code: 103,
            pressed: true,
        })
        .await
        .unwrap();
    input_tx
        .send(InputEvent::Key {
            console: 0,
            evdev_code: 103,
            pressed: false,
        })
        .await
        .unwrap();
    input_tx
        .send(InputEvent::PointerAxis {
            console: 0,
            vertical: 1,
            horizontal: 0,
        })
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;
    shutdown_tx.send(true).unwrap();
    input_task.await.unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs qemu-system-x86_64 and dbus-daemon"]
async fn live_qemu_message_bus_delivers_scanouts() {
    let dir = tempfile::tempdir().unwrap();
    let bus_sock = dir.path().join("bus.sock");
    let cfg_path = dir.path().join("dbus.conf");
    std::fs::write(
        &cfg_path,
        format!(
            r#"<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <type>session</type>
  <listen>unix:path={}</listen>
  <auth>EXTERNAL</auth>
  <policy context="default">
    <allow send_destination="*" eavesdrop="true"/>
    <allow eavesdrop="true"/>
    <allow own="*"/>
  </policy>
</busconfig>
"#,
            bus_sock.display()
        ),
    )
    .unwrap();

    let _bus = ChildGuard(
        Command::new("dbus-daemon")
            .args([
                format!("--config-file={}", cfg_path.display()),
                "--nofork".to_owned(),
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn dbus-daemon"),
    );
    for _ in 0..40 {
        if bus_sock.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let addr = format!("unix:path={}", bus_sock.display());
    let _qemu = ChildGuard(
        Command::new("qemu-system-x86_64")
            .args([
                "-machine",
                "q35",
                "-m",
                "128M",
                "-device",
                "virtio-vga",
                "-display",
                &format!("dbus,addr={addr}"),
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn qemu-system-x86_64"),
    );

    let Action::Run(config) = Config::parse(
        [
            "--dbus-addr",
            &addr,
            "--wait",
            "--audio-mode",
            "pulse", // Intentionally enabled while QEMU has no audiodev: must degrade gracefully.
        ],
        |_| None,
    )
    .unwrap() else {
        panic!("expected runnable config");
    };

    let (display_tx, mut display_rx) = display_channel();
    let (_stop_tx, stop_rx) = watch::channel(false);
    let client = tokio::time::timeout(
        Duration::from_secs(10),
        QemuClient::connect(
            &config,
            display_tx,
            AudioOut::new(),
            Microphone::new(MICROPHONE_CAPACITY),
            None,
            stop_rx,
        ),
    )
    .await
    .expect("bus connect timed out")
    .expect("connect to live QEMU via message bus");
    assert_eq!(client.consoles(), &[0]);

    let frame = tokio::time::timeout(Duration::from_secs(10), display_rx.recv())
        .await
        .expect("timed out waiting for bus-mode scanout")
        .expect("display channel closed");
    assert!(matches!(
        frame,
        DisplayEvent::ScanoutMap { console: 0, .. }
            | DisplayEvent::ScanoutInline { console: 0, .. }
            | DisplayEvent::ScanoutDmabuf { console: 0, .. }
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs qemu-system-x86_64"]
async fn live_qemu_probe_detects_consoles_audio_and_missing_vdagent() {
    let dir = tempfile::tempdir().unwrap();
    let qmp_sock = dir.path().join("qmp-probe.sock");
    let _qemu = ChildGuard(
        Command::new("qemu-system-x86_64")
            .args([
                "-machine",
                "q35",
                "-m",
                "128M",
                "-device",
                "virtio-vga",
                "-audiodev",
                "dbus,id=snd0",
                "-display",
                "dbus,p2p=yes,audiodev=snd0",
                "-qmp",
                &format!("unix:{},server=on,wait=off", qmp_sock.display()),
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn qemu-system-x86_64"),
    );

    let (_stop_tx, stop_rx) = watch::channel(false);
    let probe = tokio::time::timeout(
        Duration::from_secs(10),
        selkies_qemu::dbus::probe(
            &selkies_qemu::config::Transport::Qmp {
                socket: qmp_sock.clone(),
            },
            true,
            2,
            stop_rx,
        ),
    )
    .await
    .expect("probe timed out")
    .expect("probe live QEMU");
    assert_eq!(probe.graphic_consoles, 1);
    assert!(probe.has_audio);
    assert_eq!(
        probe.vdagent,
        Some(selkies_qemu::qmp::VdagentStatus::Absent)
    );
}

/// Sends one QMP command and returns once QEMU has answered it.
fn qmp(socket: &std::path::Path, command: &str) {
    use std::io::{BufRead, BufReader, Write};
    let mut stream = std::os::unix::net::UnixStream::connect(socket).unwrap();
    let mut lines = BufReader::new(stream.try_clone().unwrap()).lines();
    for command in [r#"{"execute":"qmp_capabilities"}"#, command] {
        writeln!(stream, "{command}").unwrap();
        let answer = lines
            .by_ref()
            .map(Result::unwrap)
            .find(|line| line.contains("\"return\"") || line.contains("\"error\""))
            .unwrap();
        assert!(answer.contains("\"return\""), "{answer}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs qemu-system-x86_64"]
async fn live_qemu_takes_back_a_caps_lock_left_on() {
    let dir = tempfile::tempdir().unwrap();
    let (ours, theirs) = (dir.path().join("qmp.sock"), dir.path().join("ctl.sock"));
    let _qemu = ChildGuard(
        Command::new("qemu-system-x86_64")
            .args(["-machine", "q35", "-m", "128M", "-device", "virtio-vga"])
            .args([
                "-display",
                "dbus,p2p=yes",
                "-boot",
                "menu=on,splash-time=60000",
            ])
            .args([
                "-qmp",
                &format!("unix:{},server=on,wait=off", ours.display()),
            ])
            .args([
                "-qmp",
                &format!("unix:{},server=on,wait=off", theirs.display()),
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn qemu-system-x86_64"),
    );
    let args = [
        "--qmp",
        ours.to_str().unwrap(),
        "--wait",
        "--audio-mode",
        "off",
    ];
    let Action::Run(config) = Config::parse(args, |_| None).unwrap() else {
        panic!("expected runnable config");
    };
    let (display, _frames) = display_channel();
    let (_stop, stopped) = watch::channel(false);
    let microphone = Microphone::new(MICROPHONE_CAPACITY);
    let connect = QemuClient::connect(
        &config,
        display,
        AudioOut::new(),
        microphone,
        None,
        stopped.clone(),
    );
    let client = tokio::time::timeout(Duration::from_secs(10), connect)
        .await
        .expect("connect timed out")
        .expect("connect to live QEMU");
    let state = client.console_state();
    let (input, receiver) = mpsc::channel(16);
    tokio::spawn(async move { client.run_input(receiver, stopped).await });

    // The firmware's boot menu reads the keyboard and keeps its lights.
    let press =
        r#"{"execute":"send-key","arguments":{"keys":[{"type":"qcode","data":"caps_lock"}]}}"#;
    tokio::time::timeout(Duration::from_secs(30), async {
        while !state.caps_lock(0) {
            qmp(&theirs, press);
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    })
    .await
    .expect("the firmware never switched the light on");
    for pressed in [true, false] {
        let key = InputEvent::Key {
            console: 0,
            evdev_code: 42, // KEY_LEFTSHIFT, which the menu ignores
            pressed,
        };
        input.send(key).await.unwrap();
    }
    // Off by the bridge's own account at once, and it would be on again by the guest's.
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(!state.caps_lock(0));
    qmp(&theirs, press);
    tokio::time::timeout(Duration::from_secs(5), async {
        while !state.caps_lock(0) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the guest's lock was still on: this press switched it off");
}

/// A webcam's server that gives every connection a ring without a picture.
fn serve_webcam(path: &std::path::Path) {
    use rustix::net::{SendAncillaryBuffer, SendAncillaryMessage, SendFlags, sendmsg};
    use std::os::fd::AsFd;
    let listener = std::os::unix::net::UnixListener::bind(path).unwrap();
    std::thread::spawn(move || {
        let ring = tempfile::tempfile().unwrap();
        ring.set_len(4096 + 2 * 4096).unwrap();
        let mut words = [
            1, 1, 1280, 720, 1, 30, 1, 2, 4096, 4096, 128, 64, 0, 6144, 0, 0_u32,
        ];
        words[0] = u32::from_le_bytes(*b"SWKC");
        words[4] = u32::from_le_bytes(*b"MJPG");
        let config = words.map(u32::to_le_bytes).concat();
        let mut clients = Vec::new();
        for client in listener.incoming() {
            let client = client.unwrap();
            let mut space = [std::mem::MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
            let mut control = SendAncillaryBuffer::new(&mut space);
            let descriptors = [ring.as_fd()];
            assert!(control.push(SendAncillaryMessage::ScmRights(&descriptors)));
            let config = [std::io::IoSlice::new(&config)];
            sendmsg(&client, &config, &mut control, SendFlags::empty()).unwrap();
            clients.push(client);
        }
    });
}

/// The firmware looks at every USB device before it boots, and gets past a camera that is there
/// from the machine's first moment.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs qemu-system-x86_64"]
async fn live_qemu_firmware_boots_with_the_camera_plugged_in() {
    for controller in ["qemu-xhci", "usb-ehci"] {
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name).display().to_string();
        serve_webcam(&dir.path().join("cam"));
        let _qemu = ChildGuard(
            Command::new("qemu-system-x86_64")
                // It starts once the camera is there.
                .args(["-machine", "q35", "-m", "128M", "-nodefaults", "-S"])
                .args(["-device", "VGA", "-display", "dbus,p2p=yes"])
                .args(["-device", controller])
                .args(["-chardev", "dbus,id=cam,name=org.qemu.usbredir.webcam"])
                .args(["-device", "usb-redir,chardev=cam"])
                .args(["-chardev", &format!("file,id=said,path={}", at("said"))])
                .args(["-device", "isa-debugcon,iobase=0x402,chardev=said"])
                .args(["-qmp", &format!("unix:{},server=on,wait=off", at("qmp"))])
                .args([
                    "-monitor",
                    &format!("unix:{},server=on,wait=off", at("hmp")),
                ])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn qemu-system-x86_64"),
        );
        let args = ["--qmp", &at("qmp"), "--wait", "--audio-mode", "null"].map(str::to_owned);
        let Action::Run(config) = Config::parse(args, |_| None).unwrap() else {
            panic!("expected runnable config");
        };
        let (display_tx, _display_rx) = display_channel();
        let (_stop_tx, stop_rx) = watch::channel(false);
        let client = QemuClient::connect(
            &config,
            display_tx,
            AudioOut::new(),
            Microphone::new(MICROPHONE_CAPACITY),
            None,
            stop_rx,
        );
        let client = tokio::time::timeout(Duration::from_secs(10), client);
        let client = client.await.expect("in time").expect("connect to QEMU");
        let camera = dir.path().join("cam");
        let camera = tokio::spawn(async move { client.run_webcam(camera).await });

        let monitor = |command: &str| {
            use std::io::{Read, Write};
            let mut monitor = std::os::unix::net::UnixStream::connect(at("hmp")).unwrap();
            monitor
                .set_read_timeout(Some(Duration::from_millis(300)))
                .unwrap();
            writeln!(monitor, "{command}").unwrap();
            let mut answer = Vec::new();
            let _ = monitor.read_to_end(&mut answer);
            String::from_utf8_lossy(&answer).into_owned()
        };
        tokio::time::sleep(Duration::from_secs(1)).await;
        monitor("cont");
        let booted = async {
            loop {
                let said = std::fs::read(at("said")).unwrap_or_default();
                if String::from_utf8_lossy(&said).contains("No bootable device") {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        };
        let booted = tokio::time::timeout(Duration::from_secs(60), booted).await;
        assert!(booted.is_ok(), "{controller}: the firmware does not get on");
        // Plugged in, and given an address by the firmware.
        let devices = monitor("info usb");
        let camera_line = devices.lines().find(|line| line.contains("480 Mb/s"));
        let camera_line = camera_line.unwrap_or_else(|| panic!("{controller}: {devices}"));
        assert!(!camera_line.contains("Device 0.0,"), "{camera_line}");
        camera.abort();
    }
}
