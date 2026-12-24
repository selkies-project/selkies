/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What a VNC server sends, through the client that reads it (`src/vnc`): the handshake of every
//! protocol version, the messages of a session with every encoding decoded into the framebuffer,
//! and the frames of a WebSocket under them. Nothing panics or reads past the input, what an
//! update changed lies in the framebuffer, and no input makes the client hold more than its
//! bounds. The input's first byte picks where the bytes enter: a whole connection, a running
//! session, a running session behind a WebSocket, or one ZRLE rectangle whose tiles the target
//! compresses itself, since a mutated zlib stream rarely gets as far as a tile.
#![no_main]

use std::io::{Cursor, Read, Write};

use flate2::Compression;
use flate2::write::ZlibEncoder;
use libfuzzer_sys::fuzz_target;

#[allow(dead_code)]
#[path = "../../src/vnc"]
mod vnc {
    pub mod framebuffer;
    pub mod handshake;
    pub mod message;
    pub mod rects;
    pub mod websocket;
    pub mod wire;
    pub mod zrle;
}

use vnc::framebuffer::{Framebuffer, PIXEL};
use vnc::message::{self, Reader};
use vnc::{handshake, websocket};

/// The most pixels a framebuffer has here: the bound's own size would spend the time on filling
/// memory.
const MOST: u32 = 1 << 18;

/// A server that talks without listening.
struct Script<'a>(Cursor<&'a [u8]>);

impl Read for Script<'_> {
    fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
        self.0.read(bytes)
    }
}

impl Write for Script<'_> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Read messages until the bytes or the client's patience end.
fn session(from: &mut impl Read, width: u16, height: u16) {
    let Ok(fb) = Framebuffer::bounded(width, height, MOST) else {
        return;
    };
    let mut reader = Reader::new(fb);
    let mut tell = |event| {
        if let message::Event::Text(text) = event {
            assert!(text.chars().count() <= message::MAX_TEXT as usize);
        }
    };
    while reader.read(from, &mut tell).is_ok() {
        let fb = &mut reader.fb;
        let pixels = usize::from(fb.width()) * usize::from(fb.height());
        assert_eq!(fb.pixels().len(), pixels * PIXEL);
        for rect in fb.damage() {
            assert!(!rect.is_empty() && fb.admit(*rect).is_ok(), "{rect:?}");
        }
        fb.settle();
    }
}

fuzz_target!(|data: &[u8]| {
    let Some((&pick, data)) = data.split_first() else {
        return;
    };
    let mut from = Script(Cursor::new(data));
    match pick % 4 {
        0 => {
            let password = if pick & 4 == 0 { "" } else { "password" };
            if let Ok(init) = handshake::open(&mut from, password) {
                session(&mut from, init.width, init.height);
            }
        }
        1 => session(&mut from, 200, 150),
        2 => session(&mut websocket::Incoming::new(from, |_| {}), 200, 150),
        _ => {
            let Some((&[x, y, w, h], tiles)) = data.split_first_chunk() else {
                return;
            };
            let [x, y, w, h] = [x, y, w, h].map(u16::from);
            let mut packed = ZlibEncoder::new(Vec::new(), Compression::fast());
            if packed
                .write_all(tiles)
                .and_then(|()| packed.flush())
                .is_err()
            {
                return;
            }
            let packed = packed.get_ref();
            let mut wire = vec![0, 0, 0, 1];
            wire.extend([x, y, w, h].iter().flat_map(|v| v.to_be_bytes()));
            wire.extend(16i32.to_be_bytes());
            wire.extend((packed.len() as u32).to_be_bytes());
            wire.extend(packed);
            session(&mut &wire[..], 511, 511);
        }
    }
});
