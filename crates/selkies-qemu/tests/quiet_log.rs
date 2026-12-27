// SPDX-License-Identifier: MPL-2.0
/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What a guest can make the host log, in a process of its own for the logger it installs.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use log::{LevelFilter, Log, Metadata, Record};
use selkies_qemu::agent::protocol::{Capabilities, Reader, Writer, kind};
use selkies_qemu::agent::{Agent, files};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::sync::{mpsc, watch};

static LINES: AtomicUsize = AtomicUsize::new(0);

struct Counter;

impl Log for Counter {
    fn enabled(&self, _metadata: &Metadata) -> bool {
        true
    }

    fn log(&self, _record: &Record) {
        LINES.fetch_add(1, Ordering::Relaxed);
    }

    fn flush(&self) {}
}

/// Reads until the bridge said what it can do.
async fn asked(stream: &mut UnixStream, reader: &mut Reader, left: &mut Vec<u8>) {
    loop {
        let mut input = left.as_slice();
        let heard = reader.next(&mut input, true).unwrap();
        *left = input.to_vec();
        match heard {
            Some((kind::CAPABILITIES, _)) => return,
            Some(_) => {}
            None => assert!(stream.read_buf(left).await.unwrap() > 0),
        }
    }
}

#[tokio::test]
async fn a_guest_that_restarts_its_agent_in_a_loop_does_not_fill_the_log() {
    log::set_logger(&Counter).unwrap();
    log::set_max_level(LevelFilter::Info);
    let agent = Arc::new(Agent::new(true));
    let (_open, opened) = watch::channel(true);
    let (plugged, mut streams) = mpsc::channel(1);
    let served = Arc::clone(&agent);
    tokio::spawn(async move {
        let (_files, mut receiver) = files();
        let plug = || {
            let (ours, theirs) = UnixStream::pair().unwrap();
            plugged.try_send(theirs).unwrap();
            std::future::ready(Ok(ours))
        };
        let shows = || [(0, 0); 2];
        served.run(opened, plug, shows, None, &mut receiver).await;
    });
    let mut stream = streams.recv().await.unwrap();
    let (mut reader, mut left) = (Reader::default(), Vec::new());
    let says = |asks: u32| {
        let can = Capabilities::MOUSE_STATE.0;
        let mut writer = Writer::default();
        writer.push(
            kind::CAPABILITIES,
            &[asks.to_le_bytes(), can.to_le_bytes()].concat(),
            bytes::Bytes::new(),
        );
        let mut out = Vec::new();
        writer.write(&mut out, usize::MAX);
        out
    };
    let restarts = async {
        for _ in 0..1000 {
            asked(&mut stream, &mut reader, &mut left).await;
            stream.write_all(&says(0)).await.unwrap();
            while !agent.takes_mouse() {
                tokio::task::yield_now().await;
            }
            stream.write_all(&says(1)).await.unwrap();
            while agent.takes_mouse() {
                tokio::task::yield_now().await;
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(60), restarts)
        .await
        .expect("the bridge goes on with every agent");
    let lines = LINES.load(Ordering::Relaxed);
    assert!((1..=20).contains(&lines), "{lines} lines");
}
