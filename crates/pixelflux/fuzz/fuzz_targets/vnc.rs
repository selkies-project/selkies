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
//! session, a running session behind a WebSocket, one ZRLE rectangle whose tiles the target
//! compresses itself, since a mutated zlib stream rarely gets as far as a tile, or a Tight rectangle
//! or an extended clipboard message whose pixels or text it compresses for the same reason.
#![no_main]

use std::io::{Cursor, Read, Write};

use flate2::Compression;
use flate2::write::ZlibEncoder;
use libfuzzer_sys::fuzz_target;

#[allow(dead_code)]
#[path = "../../src/vnc"]
mod vnc {
    pub mod clipboard;
    pub mod framebuffer;
    pub mod handshake;
    pub mod inflate;
    pub mod logins;
    pub mod message;
    pub mod rects;
    pub mod tight;
    pub mod websocket;
    pub mod wire;
    pub mod zrle;
}

use vnc::clipboard::{Clipboard, MAX_TEXT, Told};
use vnc::framebuffer::{Framebuffer, PIXEL};
use vnc::message::{self, Reader};
use vnc::{handshake, websocket};

/// The most pixels a framebuffer has here: the bound's own size would spend the time on filling
/// memory.
const MOST: u32 = 1 << 18;

/// A server that talks without listening, over a connection that says it can be encrypted.
struct Script<'a>(Cursor<&'a [u8]>);

impl handshake::Stream for Script<'_> {
    fn can_encrypt(&self) -> bool {
        true
    }

    fn encrypt(&mut self) -> Result<(), handshake::Failure> {
        Ok(())
    }
}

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

/// `plain` as one zlib stream up to a flush.
fn packed(plain: &[u8]) -> Vec<u8> {
    let mut stream = ZlibEncoder::new(Vec::new(), Compression::fast());
    let _ = stream.write_all(plain).and_then(|()| stream.flush());
    stream.get_ref().clone()
}

/// Read messages until the bytes or the client's patience end.
fn session(from: &mut impl Read, width: u16, height: u16) {
    let Ok(fb) = Framebuffer::bounded(width, height, MOST) else {
        return;
    };
    let mut reader = Reader::new(fb);
    let mut ours = Clipboard::default();
    let mut tell = |event| match event {
        message::Event::Clipboard(Told::Text(text)) => {
            assert!(text.chars().count() <= MAX_TEXT as usize);
        }
        message::Event::Clipboard(Told::Word(word)) => {
            let _ = ours.answer(word);
            assert!(ours.give("\u{d55c}\n".into()).len() < 64);
        }
        message::Event::Fence(Some(fence)) => {
            assert!(message::fence(&fence).len() <= 9 + 64);
        }
        _ => {}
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

/// A session of one rectangle: its position and size, its encoding, and its data.
fn rectangle(at: [u8; 4], encoding: i32, data: &[u8]) {
    let mut wire = vec![0, 0, 0, 1];
    wire.extend(at.iter().flat_map(|&v| u16::from(v).to_be_bytes()));
    wire.extend(encoding.to_be_bytes());
    wire.extend(data);
    session(&mut &wire[..], 511, 511);
}

/// One Tight rectangle: its position and size, its control byte, what its filter needs, and then
/// its pixels before they are compressed, or its JPEG.
fn tight(data: &[u8]) {
    let Some((&[x, y, w, h, control], rest)) = data.split_first_chunk() else {
        return;
    };
    let form = control >> 4;
    let head = match (form, rest) {
        (0b0100..=0b0111, [1, last, ..]) => 2 + (usize::from(*last) + 1) * 3,
        (0b0100..=0b0111, _) => 1,
        _ => 0,
    };
    let Some((head, plain)) = rest.split_at_checked(head) else {
        return;
    };
    let body = match form {
        0b1001 => plain.to_vec(),
        0..=0b0111 if plain.len() >= 12 => packed(plain),
        _ => return rectangle([x, y, w, h], 7, &[&[control], head, plain].concat()),
    };
    let length = body.len();
    let length = [
        length as u8 | 0x80,
        (length >> 7) as u8 | 0x80,
        (length >> 14) as u8,
    ];
    let wire = [&[control], head, &length, &body].concat();
    rectangle([x, y, w, h], 7, &wire);
}

/// One extended clipboard message, the first four bytes its flags and the rest its text before it
/// is compressed: whatever they hold, the message after it is read where it begins.
fn clipboard(data: &[u8]) {
    let Some((flags, plain)) = data.split_first_chunk::<4>() else {
        return;
    };
    let body = [&flags[..], &packed(plain)].concat();
    let mut wire = vec![3, 0, 0, 0];
    wire.extend((-(body.len() as i32)).to_be_bytes());
    wire.extend(body);
    // A bell.
    wire.push(2);
    let mut reader = Reader::new(Framebuffer::bounded(1, 1, MOST).expect("a pixel"));
    let mut from = &wire[..];
    assert!(reader.read(&mut from, &mut |_| {}).is_ok());
    assert_eq!(from, [2]);
}

fuzz_target!(|data: &[u8]| {
    let Some((&pick, data)) = data.split_first() else {
        return;
    };
    if pick & 8 != 0 {
        return clipboard(data);
    }
    if pick & 128 != 0 {
        return tight(data);
    }
    let mut from = Script(Cursor::new(data));
    match pick % 4 {
        0 => {
            let password = if pick & 4 == 0 { "" } else { "password" };
            let credentials = handshake::Credentials {
                username: if pick & 16 == 0 { "" } else { "user" },
                password,
                encrypted: (pick & 32 != 0).then_some(handshake::Demand::Username),
                vencrypt: pick & 64 == 0,
                weak_login: true,
            };
            if let Ok(init) = handshake::open(&mut from, &credentials) {
                session(&mut from, init.width, init.height);
            }
        }
        1 => session(&mut from, 200, 150),
        2 => session(&mut websocket::Incoming::new(from, |_| {}), 200, 150),
        _ => {
            let Some((&at, tiles)) = data.split_first_chunk() else {
                return;
            };
            let packed = packed(tiles);
            let length = (packed.len() as u32).to_be_bytes();
            rectangle(at, 16, &[&length[..], &packed].concat());
        }
    }
});
