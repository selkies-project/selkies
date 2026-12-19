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
        async move { client.run_input(input_rx, None, shutdown_rx).await }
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
