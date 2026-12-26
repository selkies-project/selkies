// SPDX-License-Identifier: MPL-2.0
/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What the log says of a wait for QEMU, in a process of its own as the logger is one's.

use std::sync::Mutex;
use std::time::Duration;

use log::{LevelFilter, Log, Metadata, Record};
use selkies_qemu::agent;
use selkies_qemu::config::{Action, Config};
use tokio::sync::watch;

static SAID: Mutex<Vec<String>> = Mutex::new(Vec::new());

struct Said;

impl Log for Said {
    fn enabled(&self, _: &Metadata<'_>) -> bool {
        true
    }

    fn log(&self, record: &Record<'_>) {
        if record.target() == "qemu" {
            SAID.lock().unwrap().push(record.args().to_string());
        }
    }

    fn flush(&self) {}
}

#[tokio::test]
async fn a_wait_says_once_what_it_waits_for() {
    log::set_logger(&Said).unwrap();
    // The server's level without `--debug`.
    log::set_max_level(LevelFilter::Info);
    let folder = tempfile::tempdir().unwrap();
    let socket = folder.path().join("mistyped.sock");
    let arguments = ["--qmp", socket.to_str().unwrap(), "--wait"];
    let Action::Run(config) = Config::parse(arguments, |_| None).unwrap() else {
        panic!("expected a run");
    };
    let (stop, stopped) = watch::channel(false);
    let waiting = tokio::spawn(async move {
        let (_, densities) = watch::channel([0; 2]);
        selkies_qemu::run(&config, densities, agent::files().1, stopped).await
    });
    // Long enough for several looks.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    stop.send(true).unwrap();
    let _ = waiting.await.unwrap();
    let said = SAID.lock().unwrap();
    let waits: Vec<_> = said
        .iter()
        .filter(|line| line.contains("waiting"))
        .collect();
    assert_eq!(waits.len(), 1, "{said:?}");
    assert!(waits[0].contains("mistyped.sock"), "{said:?}");
}
