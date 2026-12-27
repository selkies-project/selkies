/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! A virtual machine's guest as it may write to its agent's peer (`selkies-qemu/src/agent`), while
//! the host copies, moves the pointer, and sends files: nothing panics, the guest hears of no copy
//! but the one last offered, a copy of its own is what it says, no more is held than came, and what
//! goes to the guest is a stream in step. The input is steps, each its kind, a length, and data.
#![no_main]

use bytes::Bytes;
use libfuzzer_sys::fuzz_target;

#[allow(
    dead_code,
    reason = "the bridge reads and writes more than this target"
)]
#[path = "../../../selkies-qemu/src/agent/peer.rs"]
mod peer;
#[allow(
    dead_code,
    reason = "the bridge reads and writes more than this target"
)]
#[path = "../../../selkies-qemu/src/agent/protocol.rs"]
mod protocol;
/// What the peer takes of `size.rs`, whose clock this target has no use for.
mod size {
    pub type Screens = [(u32, u32); 2];
}

use peer::{Event, Peer};
use protocol::{Copied, Kind, Mouse, Reader, Writer, kind};

/// A message of the guest's in chunks, so that the stream itself is in step.
fn message(data: &[u8]) -> Vec<u8> {
    let (kind, body) = data
        .split_first()
        .map_or((0, data), |(kind, body)| (*kind, body));
    let mut writer = Writer::default();
    writer.push(u32::from(kind), body, Bytes::new());
    let mut stream = Vec::new();
    writer.write(&mut stream, usize::MAX);
    stream
}

fuzz_target!(|data: &[u8]| {
    let mut steps = data;
    let mut peer = Peer::new(data.len() % 8 != 7);
    let mut heard = Reader::default();
    let mut offered: Option<Bytes> = None;
    let mut wanted = 0;
    while let [step, size, rest @ ..] = steps {
        let (data, rest) = rest.split_at(usize::from(*size).min(rest.len()));
        steps = rest;
        let said = match step % 8 {
            0 => data.to_vec(),
            1..=3 => message(data),
            4 => {
                offered = (!data.is_empty()).then(|| Bytes::copy_from_slice(data));
                peer.copied(offered.clone().map(|data| Copied {
                    kind: Kind::Png,
                    data,
                }));
                Vec::new()
            }
            5 => {
                peer.point(Mouse::default());
                Vec::new()
            }
            6 => {
                let name = String::from_utf8_lossy(data);
                if peer.start_file(&name, u64::from(*size)).is_ok() {
                    wanted = u64::from(*size);
                }
                let longest = if size % 3 == 0 { 100 } else { 240 };
                let name = peer::file_name(&name, size % 2 == 0, longest);
                assert!(!name.is_empty() && name.len() <= 2000);
                assert!(!name.contains(|c: char| c.is_control() || c == '\\'));
                assert!(name.split('/').all(|part| !["", ".", ".."].contains(&part)));
                Vec::new()
            }
            _ => {
                if let Some(left) = peer.wants() {
                    assert!(left <= wanted);
                    let piece = left.min(u64::from(*size));
                    wanted -= piece;
                    peer.file_data(vec![0; usize::try_from(piece).unwrap()].into());
                }
                Vec::new()
            }
        };
        let Ok(events) = peer.receive(&said) else {
            return;
        };
        for event in events {
            if let Event::Copied(Some(Copied { kind, data })) = event {
                assert!(!data.is_empty() && data.len() <= protocol::MAX_COPY && kind.fits(&data));
            }
        }
        let mut stream = Vec::new();
        peer.write(&mut stream, usize::MAX);
        let mut stream = stream.as_slice();
        while let Some((kind, body)) = heard.next(&mut stream, true).expect("a stream in step") {
            // With or without a selection, a copy ends in the bytes of the one offered.
            if kind == kind::CLIPBOARD && body.len() > 8 {
                assert!(
                    offered
                        .as_ref()
                        .is_some_and(|offered| body.ends_with(offered))
                );
            }
        }
        assert_eq!(heard.held(), 0);
    }
});
