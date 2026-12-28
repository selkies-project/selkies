/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Whole captures against a scripted server on a local socket, through `ScreenCapture` as a
//! consumer drives them.

use std::io::{ErrorKind, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::session::MIN_BACKOFF;
use super::{Password, Pointer, Trouble};
use crate::sink::{CursorImage, Frame};
use crate::{CaptureSettings, Error, ScreenCapture};

/// How long anything a test waits for may take.
const PATIENCE: Duration = Duration::from_secs(20);

/// A message of the client, as far as the tests tell them apart.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Heard {
    PixelFormat,
    /// Whether the pointer is the client's to draw, with its transparency, and a JPEG is taken.
    Encodings {
        cursor: bool,
        alpha: bool,
        jpeg: bool,
    },
    Request {
        incremental: bool,
        size: (u16, u16),
    },
    Key(Vec<u8>),
    Pointer(Vec<u8>),
    Text(Vec<u8>),
    /// The word that a text is taken in TightVNC's message for UTF-8, and such a text.
    TakesUtf8,
    Utf8(Vec<u8>),
    Size(u16, u16),
    /// Updates are wanted as they come, for a framebuffer of this size.
    Continuous(u16, u16),
    /// The flags and the payload of a fence.
    Fence(u32, Vec<u8>),
}

/// The server's end of one connection.
struct Peer<S = TcpStream>(S);

/// A server's socket and the settings that name it.
fn listen(scheme: &str) -> (TcpListener, CaptureSettings) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let settings = CaptureSettings {
        vnc_url: format!("{scheme}://{}", listener.local_addr().unwrap()),
        use_cpu: true,
        omit_stripe_headers: true,
        ..CaptureSettings::default()
    };
    (listener, settings)
}

impl Peer {
    /// Take a connection and shake hands without authentication, up to a framebuffer of `size`.
    fn accept(listener: &TcpListener, size: (u16, u16)) -> Self {
        let mut peer = Self::connected(listener);
        peer.shake(size);
        peer
    }

    fn connected(listener: &TcpListener) -> Self {
        let (stream, _) = listener.accept().unwrap();
        stream.set_read_timeout(Some(PATIENCE)).unwrap();
        stream.set_nodelay(true).unwrap();
        Self(stream)
    }
}

impl<S: Read + Write> Peer<S> {
    fn shake(&mut self, size: (u16, u16)) {
        self.greet();
        self.init(size);
    }

    /// Agree on the protocol, and let the client in without a password.
    fn greet(&mut self) {
        self.send(b"RFB 003.008\n");
        assert_eq!(self.take::<12>(), *b"RFB 003.008\n");
        self.send(&[1, 1]);
        assert_eq!(self.take(), [1]);
        self.send(&[0; 4]);
    }

    fn init(&mut self, size: (u16, u16)) {
        self.init_named(size, "");
    }

    fn init_named(&mut self, (width, height): (u16, u16), name: &str) {
        assert_eq!(self.take(), [1], "the desktop is shared");
        self.send(&[&width.to_be_bytes()[..], &height.to_be_bytes(), &[0; 16]].concat());
        self.send(&(name.len() as u32).to_be_bytes());
        self.send(name.as_bytes());
    }

    fn send(&mut self, bytes: &[u8]) {
        self.0.write_all(bytes).unwrap();
    }

    fn take<const N: usize>(&mut self) -> [u8; N] {
        let mut bytes = [0; N];
        self.0.read_exact(&mut bytes).unwrap();
        bytes
    }

    fn take_vec(&mut self, len: usize) -> Vec<u8> {
        let mut bytes = vec![0; len];
        self.0.read_exact(&mut bytes).unwrap();
        bytes
    }

    fn hear(&mut self) -> Heard {
        let pair = |b: &[u8], at: usize| u16::from_be_bytes([b[at], b[at + 1]]);
        match self.take() {
            [0] => {
                self.take::<19>();
                Heard::PixelFormat
            }
            [2] => {
                let [_, high, low] = self.take();
                let list = self.take_vec(usize::from(u16::from_be_bytes([high, low])) * 4);
                let has = |wanted: i32| list.chunks(4).any(|e| e == wanted.to_be_bytes());
                Heard::Encodings {
                    cursor: has(-239),
                    alpha: has(-314),
                    jpeg: has(-23),
                }
            }
            [3] => {
                let body = self.take::<9>();
                Heard::Request {
                    incremental: body[0] != 0,
                    size: (pair(&body, 5), pair(&body, 7)),
                }
            }
            [4] => Heard::Key(self.take_vec(7)),
            [5] => Heard::Pointer(self.take_vec(5)),
            [6] => {
                let [_, _, _, a, b, c, d] = self.take();
                let length = i32::from_be_bytes([a, b, c, d]);
                Heard::Text(self.take_vec(length.unsigned_abs() as usize))
            }
            [150] => {
                let body = self.take::<9>();
                assert_eq!(body[..5], [1, 0, 0, 0, 0]);
                Heard::Continuous(pair(&body, 5), pair(&body, 7))
            }
            [248] => {
                let [_, _, _, a, b, c, d, length] = self.take();
                let payload = self.take_vec(usize::from(length));
                Heard::Fence(u32::from_be_bytes([a, b, c, d]), payload)
            }
            [251] => {
                let head = self.take::<7>();
                self.take_vec(usize::from(head[5]) * 16);
                Heard::Size(pair(&head, 1), pair(&head, 3))
            }
            [252] => match self.take() {
                [0, 2, 0] => {
                    let length = u32::from_be_bytes(self.take());
                    Heard::Utf8(self.take_vec(length as usize))
                }
                [0, 2, 1] => Heard::TakesUtf8,
                other => panic!("a client message of type 252, {other:?}"),
            },
            [255] => Heard::Key([vec![255], self.take_vec(11)].concat()),
            [other] => panic!("a client message of type {other}"),
        }
    }

    /// Read messages until one is `wanted`, and give the ones before it.
    fn hear_until(&mut self, wanted: impl Fn(&Heard) -> bool) -> (Vec<Heard>, Heard) {
        let mut before = Vec::new();
        loop {
            let heard = self.hear();
            if wanted(&heard) {
                return (before, heard);
            }
            before.push(heard);
        }
    }

    /// An update of one rectangle.
    fn update(&mut self, at: [u16; 4], encoding: i32, data: &[u8]) {
        let mut wire = vec![0, 0, 0, 1];
        wire.extend(at.iter().flat_map(|v| v.to_be_bytes()));
        wire.extend(encoding.to_be_bytes());
        wire.extend(data);
        self.send(&wire);
    }

    /// Paint the whole framebuffer of `size` in one color, as an RRE background.
    fn paint(&mut self, (width, height): (u16, u16), [r, g, b]: [u8; 3]) {
        self.update([0, 0, width, height], 2, &[0, 0, 0, 0, b, g, r, 0]);
    }
}

/// Start a capture on a thread of its own, its frames to the channel given back.
fn start(
    capture: &Arc<ScreenCapture>,
    settings: CaptureSettings,
) -> (
    std::thread::JoinHandle<Result<(), Error>>,
    Receiver<Vec<Frame>>,
) {
    let (tx, frames) = channel();
    let tx = Mutex::new(tx);
    let capture = capture.clone();
    let starting = std::thread::spawn(move || {
        let sink = move |frame: Vec<Frame>| {
            let _ = tx.lock().unwrap().send(frame);
        };
        capture.start_capture(Arc::new(sink), settings)
    });
    (starting, frames)
}

/// What the server's clipboard gives a capture from here on.
fn copied(capture: &ScreenCapture) -> Receiver<Vec<(String, Vec<u8>)>> {
    let (tx, copied) = channel();
    let tx = Mutex::new(tx);
    let sink = move |entries: Vec<(String, Vec<u8>)>| {
        let _ = tx.lock().unwrap().send(entries);
    };
    capture.set_clipboard_sink(Arc::new(sink)).unwrap();
    copied
}

/// Wait for a frame whose first stripe shows `rgb` in its middle at a width of `width`.
fn await_color(frames: &Receiver<Vec<Frame>>, width: u16, rgb: [u8; 3]) {
    let deadline = Instant::now() + PATIENCE;
    let mut last = None;
    while let Ok(frame) = frames.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        let picture = image::load_from_memory(&frame[0].data).unwrap().to_rgb8();
        let shown = picture
            .get_pixel(picture.width() / 2, picture.height() / 2)
            .0;
        let near = shown.iter().zip(rgb).all(|(a, b)| a.abs_diff(b) < 12);
        if picture.width() == u32::from(width) && near {
            return;
        }
        last = Some((picture.width(), shown));
    }
    panic!("no frame of {rgb:?} at a width of {width}; the last was {last:?}");
}

fn await_that(what: &str, holds: impl Fn() -> bool) {
    let deadline = Instant::now() + PATIENCE;
    while !holds() {
        assert!(Instant::now() < deadline, "{what} did not come about");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn a_servers_picture_streams_and_follows_its_changes_and_its_size() {
    let (listener, settings) = listen("tcp");
    let capture = Arc::new(ScreenCapture::new());
    let (starting, frames) = start(&capture, settings);
    let mut peer = Peer::accept(&listener, (160, 96));
    starting.join().unwrap().unwrap();
    assert!(capture.is_capturing());
    assert_eq!(peer.hear(), Heard::PixelFormat);
    let encodings = Heard::Encodings {
        cursor: true,
        alpha: true,
        jpeg: true,
    };
    assert_eq!(peer.hear(), encodings);
    let request = |incremental, size| Heard::Request { incremental, size };
    assert_eq!(peer.hear(), request(false, (160, 96)));

    peer.paint((160, 96), [200, 40, 40]);
    await_color(&frames, 160, [200, 40, 40]);
    assert_eq!(peer.hear(), request(true, (160, 96)));

    peer.update([0, 0, 320, 64], -223, &[]);
    let (_, asked) = peer.hear_until(|m| matches!(m, Heard::Request { .. }));
    assert_eq!(asked, request(false, (320, 64)));
    peer.paint((320, 64), [30, 60, 220]);
    await_color(&frames, 320, [30, 60, 220]);

    let info = capture.stream_info().unwrap().info;
    assert_eq!((info.backend, info.capture), ("vnc", "RFB"));
    assert_eq!((info.width, info.height), (320, 64));
    assert_eq!(capture.active_codec().unwrap().as_deref(), Some("jpeg"));
    assert!(capture.stream_stats().unwrap().totals.frames >= 2);
    capture.stop_capture().unwrap();
    assert!(!capture.is_capturing());
}

#[test]
fn a_lost_server_is_connected_to_again_and_its_picture_kept_meanwhile() {
    let (listener, settings) = listen("tcp");
    let capture = Arc::new(ScreenCapture::new());
    let (starting, frames) = start(&capture, settings);
    let mut peer = Peer::accept(&listener, (64, 64));
    starting.join().unwrap().unwrap();
    peer.paint((64, 64), [0, 200, 0]);
    await_color(&frames, 64, [0, 200, 0]);
    drop(peer);

    await_that("the reason", || capture.capture_state(0).1.is_some());
    assert_eq!(capture.capture_state(0).0, "running");
    assert!(capture.is_capturing());
    capture.request_idr_frame().unwrap();
    await_color(&frames, 64, [0, 200, 0]);

    // One that turns the client away is tried again too.
    let mut busy = Peer::connected(&listener);
    busy.send(b"RFB 003.008\n\0\0\0\0\x04busy");
    let _ = busy.0.shutdown(Shutdown::Write);
    let mut peer = Peer::accept(&listener, (64, 64));
    peer.paint((64, 64), [0, 0, 220]);
    await_color(&frames, 64, [0, 0, 220]);
    assert_eq!(capture.capture_state(0), ("running".to_string(), None));
    capture.stop_capture().unwrap();
}

/// Watch `listener` for twice the wait before a second attempt, which fails the test as it comes.
fn nobody_connects(listener: &TcpListener) {
    listener.set_nonblocking(true).unwrap();
    let until = Instant::now() + 2 * MIN_BACKOFF;
    while Instant::now() < until {
        let kind = listener.accept().map_err(|e| e.kind());
        assert!(matches!(kind, Err(ErrorKind::WouldBlock)), "{kind:?}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn a_refused_password_fails_the_start_with_the_reason_and_is_not_tried_again() {
    let (listener, mut settings) = listen("tcp");
    settings.vnc_password = Password::new("hunter2");
    assert!(!format!("{settings:?}").contains("hunter2"));
    let capture = Arc::new(ScreenCapture::new());
    let (starting, _frames) = start(&capture, settings);
    let mut peer = Peer::connected(&listener);
    peer.send(b"RFB 003.008\n\x01\x02");
    peer.take::<13>();
    peer.send(&[5; 16]);
    peer.take::<16>();
    peer.send(b"\0\0\0\x01\0\0\0\x05wrong");
    let error = starting.join().unwrap().unwrap_err().to_string();
    assert!(error.contains("refused the password: wrong"), "{error}");
    assert!(!error.contains("hunter2"));
    assert!(!capture.is_capturing());
    assert_eq!(capture.remote().unwrap().trouble(), Some(Trouble::Login));
    nobody_connects(&listener);
}

/// Such a server may be holding the address off for passwords it refused.
#[test]
fn a_server_that_turns_the_first_connection_away_is_not_tried_again() {
    let (listener, settings) = listen("tcp");
    let capture = Arc::new(ScreenCapture::new());
    let (starting, _frames) = start(&capture, settings);
    let mut peer = Peer::connected(&listener);
    peer.send(b"RFB 003.008\n\0\0\0\0\x08too many");
    let error = starting.join().unwrap().unwrap_err().to_string();
    assert!(
        error.contains("refused the connection: too many"),
        "{error}"
    );
    assert!(!capture.is_capturing());
    assert_eq!(capture.remote().unwrap().trouble(), Some(Trouble::Refused));
    nobody_connects(&listener);
}

/// What a client's `public` value and the server's own `secret` agree on, as long as `prime`.
fn agreed(public: &[u8], secret: u32, prime: &[u8]) -> Vec<u8> {
    let number = num_bigint::BigUint::from_bytes_be;
    let shared = number(public).modpow(&secret.into(), &number(prime));
    let shared = shared.to_bytes_be();
    [vec![0; prime.len() - shared.len()], shared].concat()
}

/// The user name and the password in the opened `fields`, the first `split` bytes long.
fn login_in(fields: &[u8], split: usize) -> [String; 2] {
    let (name, word) = fields.split_at(split);
    [name, word].map(|field| {
        let end = field.iter().position(|&byte| byte == 0).unwrap();
        String::from_utf8(field[..end].to_vec()).unwrap()
    })
}

/// Take a type 30 login: the secret agreed on opens it.
fn take_diffie_hellman(peer: &mut Peer) -> [String; 2] {
    use aes::cipher::{BlockCipherDecrypt, KeyInit};
    use md5::Digest;
    let (prime, secret) = ([0xfb; 128], 0x1234_5677);
    let ours = agreed(&[2], secret, &prime);
    peer.send(&[&[0, 2, 0, 128][..], &prime, &ours].concat());
    let mut fields = peer.take::<128>();
    let shared = agreed(&peer.take::<128>(), secret, &prime);
    let cipher = aes::Aes128::new(&md5::Md5::digest(shared));
    for block in fields.as_chunks_mut::<16>().0 {
        cipher.decrypt_block(block.into());
    }
    login_in(&fields, 64)
}

/// Take a type 113 login the same way.
fn take_ms_logon(peer: &mut Peer) -> [String; 2] {
    use des::cipher::BlockCipherDecrypt;
    let (prime, secret) = (0xffff_ffff_ffff_ffc5_u64.to_be_bytes(), 0x7654_3211);
    let ours = agreed(&[5], secret, &prime);
    peer.send(&[&5_u64.to_be_bytes()[..], &prime, &ours].concat());
    let shared: [u8; 8] = agreed(&peer.take::<8>(), secret, &prime)
        .try_into()
        .unwrap();
    let cipher = super::logins::vnc_des(shared);
    let mut fields = peer.take::<320>();
    for field in fields.chunks_mut(256) {
        let mut last = shared;
        for block in field.as_chunks_mut::<8>().0 {
            let sealed = *block;
            cipher.decrypt_block(block.into());
            block.iter_mut().zip(last).for_each(|(b, l)| *b ^= l);
            last = sealed;
        }
    }
    login_in(&fields, 256)
}

#[test]
fn a_server_without_tls_opens_the_login_the_settings_let_it_have() {
    for (kind, take) in [
        (30, take_diffie_hellman as fn(&mut Peer) -> _),
        (113, take_ms_logon),
    ] {
        let (listener, mut settings) = listen("tcp");
        settings.vnc_username = "J\u{fc}rgen".into();
        settings.vnc_password = Password::new("a long pass phrase");
        settings.vnc_weak_login = true;
        let capture = Arc::new(ScreenCapture::new());
        let (starting, frames) = start(&capture, settings.clone());
        let mut peer = Peer::connected(&listener);
        peer.send(&[&b"RFB 003.889\n\x02\x02"[..], &[kind]].concat());
        assert_eq!(peer.take::<13>()[12], kind);
        assert_eq!(take(&mut peer), ["J\u{fc}rgen", "a long pass phrase"]);
        peer.send(&[0; 4]);
        peer.init((64, 64));
        starting.join().unwrap().unwrap();
        // A Tight fill.
        peer.update([0, 0, 64, 64], 7, &[0x80, 30, 60, 220]);
        await_color(&frames, 64, [30, 60, 220]);
        capture.stop_capture().unwrap();

        settings.vnc_weak_login = false;
        let capture = Arc::new(ScreenCapture::new());
        let (starting, _frames) = start(&capture, settings);
        let mut peer = Peer::connected(&listener);
        peer.send(&[&b"RFB 003.889\n\x02\x02"[..], &[kind]].concat());
        let mut heard = Vec::new();
        let _ = peer.0.read_to_end(&mut heard);
        assert_eq!(heard, b"RFB 003.008\n");
        let error = starting.join().unwrap().unwrap_err().to_string();
        assert!(error.contains("vnc_weak_login"), "{error}");
    }
}

#[test]
fn a_stop_ends_a_start_whose_server_says_nothing() {
    let (listener, settings) = listen("tcp");
    let capture = Arc::new(ScreenCapture::new());
    let (starting, _frames) = start(&capture, settings);
    let _silent = Peer::connected(&listener);
    let since = Instant::now();
    capture.stop_capture().unwrap();
    assert_eq!(starting.join().unwrap(), Ok(()));
    assert!(since.elapsed() < Duration::from_secs(5));
    assert!(!capture.is_capturing());
}

/// As a page opened on the console of a machine that is started after it.
#[test]
fn a_server_that_is_not_up_yet_is_shown_once_it_is_at_the_size_asked_for() {
    let (listener, settings) = listen("tcp");
    let address = listener.local_addr().unwrap();
    drop(listener);
    let capture = Arc::new(ScreenCapture::new());
    let (starting, frames) = start(&capture, settings);
    starting.join().unwrap().unwrap();
    let (state, why) = capture.capture_state(0);
    assert_eq!(state, "running");
    assert!(why.is_some_and(|why| why.contains("cannot connect")));
    let remote = capture.remote().unwrap();
    assert_eq!(remote.trouble(), Some(Trouble::Away));
    assert!(!remote.resize(100, 100), "nobody takes it yet");

    let listener = TcpListener::bind(address).unwrap();
    let mut peer = Peer::accept(&listener, (64, 64));
    let mut screen = [0; 20];
    screen[0] = 1;
    peer.update([0, 0, 64, 64], -308, &screen);
    let (_, size) = peer.hear_until(|m| matches!(m, Heard::Size(..)));
    assert_eq!(size, Heard::Size(100, 100));
    peer.paint((64, 64), [0, 200, 0]);
    await_color(&frames, 64, [0, 200, 0]);
    assert_eq!(capture.capture_state(0), ("running".to_string(), None));
    assert_eq!(remote.trouble(), None);
    capture.stop_capture().unwrap();
}

#[test]
fn keys_and_the_pointer_leave_while_an_update_is_half_read() {
    let (listener, settings) = listen("tcp");
    let capture = Arc::new(ScreenCapture::new());
    let (starting, _frames) = start(&capture, settings);
    let mut peer = Peer::accept(&listener, (64, 64));
    starting.join().unwrap().unwrap();
    // The server takes key numbers, then stops in the middle of a raw rectangle.
    peer.update([0; 4], -258, &[]);
    peer.hear_until(|m| {
        matches!(
            m,
            Heard::Request {
                incremental: true,
                ..
            }
        )
    });
    peer.update([0, 0, 64, 64], 0, &[0; 1000]);

    let remote = capture.remote().unwrap();
    assert!(remote.key(0x61, true, Some(0x1e)));
    assert!(remote.key(0x61, false, None));
    assert!(remote.pointer(500, 7, 1));
    let input: Vec<Heard> = (0..3).map(|_| peer.hear()).collect();
    assert_eq!(
        input,
        [
            Heard::Key(vec![255, 0, 0, 1, 0, 0, 0, 0x61, 0, 0, 0, 0x1e]),
            Heard::Key(vec![0, 0, 0, 0, 0, 0, 0x61]),
            Heard::Pointer(vec![1, 0, 63, 0, 7]),
        ]
    );
    capture.stop_capture().unwrap();
    assert!(!remote.key(0x61, true, None), "nothing takes it any more");
}

#[test]
fn the_pointer_is_where_the_machine_moved_it_until_it_is_put_again() {
    let (listener, settings) = listen("tcp");
    let capture = Arc::new(ScreenCapture::new());
    let (starting, _frames) = start(&capture, settings);
    let mut peer = Peer::accept(&listener, (64, 64));
    starting.join().unwrap().unwrap();
    let remote = capture.remote().unwrap();
    peer.update([30, 20, 0, 0], -232, &[]);
    await_that("the machine's move", || remote.moved_to() == Some((30, 20)));
    assert!(remote.pointer(30, 20, 1 << 4) && remote.pointer(30, 20, 0));
    assert_eq!(remote.moved_to(), Some((30, 20)), "the wheel turned there");
    peer.update([0, 0, 16, 64], -223, &[]);
    await_that("the smaller size", || remote.moved_to() == Some((15, 20)));
    assert!(remote.pointer(9, 8, 0));
    assert_eq!(remote.moved_to(), None);
    capture.stop_capture().unwrap();
}

#[test]
fn a_servers_word_on_the_pointer_is_not_taken_where_it_is_of_a_move_from_here() {
    let start = Instant::now();
    let after = |ms| start + Duration::from_millis(ms);
    let mut pointer = Pointer::default();
    pointer.put((9, 8), start);
    pointer.told((30, 20), after(100));
    assert_eq!(pointer.moved, None, "it crossed the move");
    pointer.told((9, 8), after(1000));
    assert_eq!(pointer.moved, None, "it is the move");
    pointer.told((30, 20), after(1100));
    assert_eq!(pointer.moved, Some((30, 20)));
    pointer.put((30, 20), after(1200));
    pointer.told((31, 20), after(1201));
    assert_eq!(pointer.moved, Some((31, 20)), "a button is no move");
    pointer.told((9, 8), after(1300));
    assert_eq!(pointer.moved, Some((9, 8)), "it went back");
}

#[test]
fn a_size_asked_for_reaches_a_server_that_takes_one() {
    let (listener, settings) = listen("tcp");
    let capture = Arc::new(ScreenCapture::new());
    let (starting, frames) = start(&capture, settings);
    let mut peer = Peer::accept(&listener, (64, 64));
    starting.join().unwrap().unwrap();
    let remote = capture.remote().unwrap();
    assert_eq!(remote.size(), None);
    let mut screen = [0; 20];
    screen[0] = 1;
    // None is sent before the server showed that it takes a size, and the last one asked for once
    // it did.
    peer.hear_until(|m| matches!(m, Heard::Request { .. }));
    remote.resize(90, 90);
    remote.resize(100, 100);
    remote.key(0x61, true, None);
    assert!(matches!(peer.hear(), Heard::Key(_)));
    peer.update([0, 0, 64, 64], -308, &screen);
    let (_, size) = peer.hear_until(|m| matches!(m, Heard::Size(..)));
    assert_eq!(size, Heard::Size(100, 100));
    // The request that follows the update, so the next one heard follows the size's.
    peer.hear_until(|m| matches!(m, Heard::Request { .. }));

    remote.resize(128, 80);
    let (_, size) = peer.hear_until(|m| matches!(m, Heard::Size(..)));
    assert_eq!(size, Heard::Size(128, 80));
    peer.update([1, 0, 128, 80], -308, &screen);
    let (_, asked) = peer.hear_until(|m| matches!(m, Heard::Request { .. }));
    assert_eq!(
        asked,
        Heard::Request {
            incremental: true,
            size: (128, 80)
        }
    );
    peer.paint((128, 80), [90, 90, 200]);
    await_color(&frames, 128, [90, 90, 200]);
    assert_eq!(remote.size(), Some((128, 80)));
    capture.stop_capture().unwrap();
}

#[test]
fn an_update_the_server_lost_is_asked_for_again_after_input() {
    let (listener, settings) = listen("tcp");
    let capture = Arc::new(ScreenCapture::new());
    let (starting, _frames) = start(&capture, settings);
    let mut peer = Peer::accept(&listener, (64, 64));
    starting.join().unwrap().unwrap();
    peer.paint((64, 64), [9, 9, 9]);
    peer.hear_until(|m| {
        matches!(
            m,
            Heard::Request {
                incremental: true,
                ..
            }
        )
    });
    capture.remote().unwrap().key(0x61, true, None);
    let since = Instant::now();
    peer.hear_until(|m| {
        matches!(
            m,
            Heard::Request {
                incremental: false,
                ..
            }
        )
    });
    let waited = since.elapsed();
    assert!(
        waited > Duration::from_millis(500) && waited < Duration::from_secs(5),
        "{waited:?}"
    );
    capture.stop_capture().unwrap();
}

/// Run the named test by itself in a child process, for one that looks at the pointer, of which the
/// process has one: each connection of a test beside it hands on another. True in the parent, which
/// has nothing left to do; false in the child, where the test goes on.
fn rerun_alone(test: &str) -> bool {
    const CHILD: &str = "PIXELFLUX_VNC_TEST_ALONE";
    if std::env::var_os(CHILD).is_some() {
        return false;
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture"])
        .env(CHILD, "1")
        .output()
        .expect("the test binary runs");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{test} alone: {}\n{stdout}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr),
    );
    true
}

#[test]
fn the_cursor_and_the_clipboard_pass_beside_the_picture() {
    if rerun_alone("vnc::tests::the_cursor_and_the_clipboard_pass_beside_the_picture") {
        return;
    }
    let (listener, settings) = listen("tcp");
    let capture = Arc::new(ScreenCapture::new());
    let (starting, _frames) = start(&capture, settings);
    let mut peer = Peer::accept(&listener, (64, 64));
    starting.join().unwrap().unwrap();
    let (copied_tx, copied) = channel();
    let copied_tx = Mutex::new(copied_tx);
    capture
        .set_clipboard_sink(Arc::new(move |entries: Vec<(String, Vec<u8>)>| {
            let _ = copied_tx.lock().unwrap().send(entries);
        }))
        .unwrap();

    // What a consumer that registers now is handed: an arrow, until the server sent an image.
    let shown = || {
        let images: Arc<Mutex<Vec<CursorImage>>> = Arc::default();
        let sink = images.clone();
        capture
            .set_cursor_sink(Some(Arc::new(move |image| {
                sink.lock().unwrap().push(image)
            })))
            .unwrap();
        capture.set_cursor_sink(None).unwrap();
        let first = images.lock().unwrap()[0].clone();
        assert_eq!(first.kind, "png");
        let sprite = image::load_from_memory(&first.png).unwrap().to_rgba8();
        ((first.hot_x, first.hot_y), sprite)
    };
    let (tip, arrow) = shown();
    assert_eq!((tip, arrow.dimensions()), ((0, 0), (12, 19)));
    let pixels = [(0, 0), (3, 8), (11, 0)].map(|(x, y)| arrow.get_pixel(x, y).0);
    assert_eq!(pixels, [[0, 0, 0, 255], [255; 4], [0; 4]]);
    peer.update([1, 0, 2, 1], -239, &[1, 2, 3, 0, 4, 5, 6, 0, 0b1100_0000]);
    peer.send(b"\x02\x03\0\0\0\0\0\0\x03tab");
    let text = copied.recv_timeout(PATIENCE).unwrap();
    assert_eq!(text, [("text/plain;charset=utf-8".into(), b"tab".to_vec())]);
    let (hot, sprite) = shown();
    assert_eq!((hot, sprite.get_pixel(1, 0).0), ((1, 0), [6, 5, 4, 255]));

    let entry = |mime: &str, text: &str| (mime.to_string(), text.as_bytes().to_vec());
    capture
        .set_clipboard(vec![
            entry("text/html", "<b>"),
            entry("text/plain", "\u{e9}t\u{e9}"),
        ])
        .unwrap();
    let (_, text) = peer.hear_until(|m| matches!(m, Heard::Text(_)));
    assert_eq!(text, Heard::Text(vec![0xe9, b't', 0xe9]));
    assert!(capture.set_clipboard(vec![entry("image/png", "")]).is_err());

    // With the pointer drawn into the picture the server is told to paint it.
    capture.set_cursor_rendering(true).unwrap();
    let painted = Heard::Encodings {
        cursor: false,
        alpha: false,
        jpeg: true,
    };
    peer.hear_until(|m| *m == painted);
    capture.set_cursor_rendering(false).unwrap();

    // The image outlasts a connection that is lost, and is this capture's alone: another server may
    // send none.
    drop(peer);
    let mut peer = Peer::accept(&listener, (64, 64));
    peer.hear_until(|m| matches!(m, Heard::Request { .. }));
    assert_eq!(shown().0, (1, 0));
    let (listener, settings) = listen("tcp");
    let other = Arc::new(ScreenCapture::new());
    let (starting, _frames) = start(&other, settings);
    let _other_peer = Peer::accept(&listener, (64, 64));
    starting.join().unwrap().unwrap();
    assert_eq!(shown(), (tip, arrow));
    other.stop_capture().unwrap();
    capture.stop_capture().unwrap();
}

#[test]
fn qemu_is_not_asked_for_the_pointer_whose_colors_it_exchanges() {
    for (name, alpha) in [("QEMU (guest)", false), ("QEMU", false), ("desk:1", true)] {
        let (listener, settings) = listen("tcp");
        let capture = Arc::new(ScreenCapture::new());
        let (starting, _frames) = start(&capture, settings);
        let mut peer = Peer::connected(&listener);
        peer.greet();
        peer.init_named((64, 64), name);
        starting.join().unwrap().unwrap();
        let (_, heard) = peer.hear_until(|m| matches!(m, Heard::Encodings { .. }));
        assert_eq!(
            heard,
            Heard::Encodings {
                cursor: true,
                alpha,
                jpeg: true
            },
            "{name}"
        );
        capture.stop_capture().unwrap();
    }
}

/// A picture that stands still is looked at, and no later update brings the color that a JPEG of a
/// quarter of its resolution lost.
#[test]
fn a_picture_at_rest_comes_without_jpeg_from_a_server_whose_jpeg_blurs_the_color() {
    let (listener, settings) = listen("tcp");
    let capture = Arc::new(ScreenCapture::new());
    let (starting, _frames) = start(&capture, settings);
    let mut peer = Peer::accept(&listener, (64, 64));
    starting.join().unwrap().unwrap();
    let encodings = |cursor, jpeg| Heard::Encodings {
        cursor,
        alpha: cursor,
        jpeg,
    };
    let picture = turbojpeg::Image {
        pixels: &[128; 64 * 64 * 3][..],
        width: 64,
        pitch: 64 * 3,
        height: 64,
        format: turbojpeg::PixelFormat::RGB,
    };
    let jpeg = turbojpeg::compress(picture, 100, turbojpeg::Subsamp::Sub2x2).unwrap();
    // Tight's word for a JPEG, and the length in groups of seven bits.
    assert!((128..1 << 14).contains(&jpeg.len()));
    let mut rectangle = vec![0x90, jpeg.len() as u8 | 0x80, (jpeg.len() >> 7) as u8];
    rectangle.extend(jpeg.iter());
    peer.update([0, 0, 64, 64], 7, &rectangle);
    let (before, _) = peer.hear_until(|m| *m == encodings(true, false));
    assert!(before.contains(&encodings(true, true)));
    let request = |incremental| Heard::Request {
        incremental,
        size: (64, 64),
    };
    assert_eq!(peer.hear(), request(false));
    // Neither the pointer that goes onto the picture meanwhile brings JPEG back, nor a picture that
    // was under way.
    capture.set_cursor_rendering(true).unwrap();
    assert_eq!(peer.hear(), encodings(false, false));
    assert_eq!(peer.hear(), request(false));
    peer.update([0, 0, 64, 64], 7, &rectangle);
    assert_eq!(peer.hear(), request(true));
    peer.paint((64, 64), [10, 20, 30]);
    assert_eq!(peer.hear(), encodings(false, true));
    assert_eq!(peer.hear(), request(true));
    capture.stop_capture().unwrap();
}

/// The server's word that it has fences and continuous updates.
const UNASKED: &[u8] = b"\xf8\0\0\0\x80\0\0\x01\x02hi\x96";

#[test]
fn a_server_with_continuous_updates_is_asked_for_none() {
    let (listener, settings) = listen("tcp");
    let capture = Arc::new(ScreenCapture::new());
    let (starting, frames) = start(&capture, settings);
    let mut peer = Peer::accept(&listener, (64, 64));
    starting.join().unwrap().unwrap();
    peer.hear_until(|m| matches!(m, Heard::Request { .. }));
    peer.send(UNASKED);
    assert_eq!(peer.hear(), Heard::Fence(1, b"hi".to_vec()));
    assert_eq!(peer.hear(), Heard::Continuous(64, 64));
    for color in [[200, 0, 0], [0, 200, 0], [0, 0, 200]] {
        peer.paint((64, 64), color);
        await_color(&frames, 64, color);
    }
    // Another size asks for all of it and for the updates of it.
    peer.update([0, 0, 96, 64], -223, &[]);
    assert_eq!(peer.hear(), Heard::Continuous(96, 64));
    let request = |incremental, size| Heard::Request { incremental, size };
    assert_eq!(peer.hear(), request(false, (96, 64)));
    // Ended by the server, they are asked for as ever.
    peer.send(&[150]);
    assert_eq!(peer.hear(), request(true, (96, 64)));
    peer.paint((96, 64), [90, 90, 90]);
    assert_eq!(peer.hear(), request(true, (96, 64)));
    capture.stop_capture().unwrap();
}

#[test]
fn a_text_beyond_latin_1_crosses_both_ways() {
    let (listener, settings) = listen("tcp");
    let capture = Arc::new(ScreenCapture::new());
    let (starting, _frames) = start(&capture, settings);
    let mut peer = Peer::accept(&listener, (64, 64));
    starting.join().unwrap().unwrap();
    let copied = copied(&capture);
    let text = "\u{d55c}\u{ae00}\n";
    let paste = vec![("text/plain".to_string(), text.as_bytes().to_vec())];
    let next_text = |peer: &mut Peer| match peer.hear_until(|m| matches!(m, Heard::Text(_))).1 {
        Heard::Text(body) => body,
        other => panic!("{other:?}"),
    };

    // The server takes text up to 1 KiB unasked, and says so with caps.
    peer.send(b"\x03\0\0\0\xff\xff\xff\xf8\x1f\0\0\x01\0\0\x04\0");
    assert_eq!(next_text(&mut peer)[..4], [0x1f, 0, 0, 1]);
    capture.set_clipboard(paste).unwrap();
    let given = next_text(&mut peer);
    assert_eq!(given[..4], [0x10, 0, 0, 1]);
    // It copies the same bytes, which reach the page as they left it.
    let length = -(given.len() as i32);
    peer.send(&[b"\x03\0\0\0", &length.to_be_bytes()[..], &given].concat());
    let back = copied.recv_timeout(PATIENCE).unwrap();
    assert_eq!(back[0].1, text.as_bytes());
    capture.stop_capture().unwrap();
}

#[test]
fn a_text_of_any_script_crosses_in_tightvncs_own_messages() {
    let (listener, settings) = listen("tcp");
    let capture = Arc::new(ScreenCapture::new());
    let (starting, _frames) = start(&capture, settings);
    let mut peer = Peer::connected(&listener);
    peer.send(b"RFB 003.008\n");
    peer.take::<12>();
    peer.send(&[2, 1, 16]);
    assert_eq!(peer.take(), [16], "a server names its messages there alone");
    // No tunnel, nothing to prove, and let in.
    peer.send(&[0; 12]);
    peer.init((64, 64));
    peer.send(b"\0\x01\0\x02\0\0\0\0\xfc\0\x02\0TGHTUTF8CUTS");
    peer.send(b"\xfc\0\x02\0TGHTUTF8CUTC\xfc\0\x02\x01TGHTUTF8CUTE");
    starting.join().unwrap().unwrap();
    let copied = copied(&capture);
    peer.hear_until(|m| *m == Heard::TakesUtf8);

    let text = "\u{d55c}\u{ae00} \u{20ac}\n";
    let paste = vec![("text/plain".to_string(), text.as_bytes().to_vec())];
    capture.set_clipboard(paste).unwrap();
    let (_, given) = peer.hear_until(|m| matches!(m, Heard::Text(_) | Heard::Utf8(_)));
    assert_eq!(given, Heard::Utf8(text.as_bytes().to_vec()));
    peer.send(&[b"\xfc\0\x02\0\0\0\0\x0b", text.as_bytes()].concat());
    let back = copied.recv_timeout(PATIENCE).unwrap();
    assert_eq!(back[0].1, text.as_bytes());
    capture.stop_capture().unwrap();
}

/// As a bridge does while its machine is off, and for a ticket that ran out.
#[test]
fn a_bridge_is_asked_again_unless_it_refuses_who_asks() {
    let (listener, mut settings) = listen("ws");
    settings.vnc_url.push_str("/vm/vnc");
    let capture = Arc::new(ScreenCapture::new());
    let (starting, _frames) = start(&capture, settings);
    let mut off = Peer::connected(&listener);
    off.send(b"HTTP/1.1 503 Service Unavailable\r\n\r\n");
    starting.join().unwrap().unwrap();
    assert!(capture.is_capturing());
    let mut refusing = Peer::connected(&listener);
    refusing.send(b"HTTP/1.1 403 Forbidden\r\n\r\n");
    await_that("the end", || !capture.is_capturing());
    let why = capture.capture_state(0).1.unwrap();
    assert!(why.contains("403 Forbidden"), "{why}");
}

#[test]
fn a_session_runs_through_a_websocket_bridge() {
    let (listener, mut settings) = listen("ws");
    settings.vnc_url.push_str("/vm/vnc");
    let capture = Arc::new(ScreenCapture::new());
    let (starting, frames) = start(&capture, settings);

    // The bridge: the client's side unwrapped onto the far end of a plain connection.
    let plain = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut inner = TcpStream::connect(plain.local_addr().unwrap()).unwrap();
    let mut outer = Peer::connected(&listener);
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        head.extend(outer.take::<1>());
    }
    let head = String::from_utf8(head).unwrap();
    assert!(head.starts_with("GET /vm/vnc HTTP/1.1\r\n"), "{head}");
    let key = head
        .lines()
        .find_map(|l| l.strip_prefix("Sec-WebSocket-Key: "))
        .unwrap();
    let accept = super::websocket::accept_of(key);
    outer.send(
        format!(
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n\
             Connection: Upgrade\r\nsec-websocket-accept: {accept}\r\n\r\n"
        )
        .as_bytes(),
    );
    let (mut to_client, mut from_server) =
        (outer.0.try_clone().unwrap(), inner.try_clone().unwrap());
    std::thread::spawn(move || {
        let mut bytes = [0; 100];
        while let Ok(read @ 1..) = from_server.read(&mut bytes) {
            // Every frame behind a ping, whose pong the other direction has to stand.
            let head = [0x89, 1, b'p', 0x82, read as u8];
            if to_client
                .write_all(&[&head[..], &bytes[..read]].concat())
                .is_err()
            {
                break;
            }
        }
    });
    let pongs = Arc::new(Mutex::new(0));
    let counted = pongs.clone();
    std::thread::spawn(move || {
        loop {
            let mut head = [0; 6];
            if outer.0.read_exact(&mut head).is_err() {
                break;
            }
            let mut payload = outer.take_vec(usize::from(head[1] & 0x7f));
            for (byte, mask) in payload.iter_mut().zip(head[2..].iter().cycle()) {
                *byte ^= mask;
            }
            match head[0] {
                0x82 => inner.write_all(&payload).unwrap(),
                0x8a => *counted.lock().unwrap() += usize::from(payload == b"p"),
                other => panic!("a frame of {other:#x}"),
            }
        }
    });

    let mut peer = Peer::accept(&plain, (64, 64));
    starting.join().unwrap().unwrap();
    peer.paint((64, 64), [180, 180, 20]);
    await_color(&frames, 64, [180, 180, 20]);
    await_that("a pong", || *pongs.lock().unwrap() > 0);
    capture.stop_capture().unwrap();
}

#[test]
fn a_hostile_picture_ends_the_connection_and_not_the_capture() {
    let (listener, settings) = listen("tcp");
    let capture = Arc::new(ScreenCapture::new());
    let (starting, frames) = start(&capture, settings);
    let mut peer = Peer::accept(&listener, (64, 64));
    starting.join().unwrap().unwrap();
    peer.update([0, 0, 65535, 65535], 16, &[0xff; 64]);
    let mut peer = Peer::accept(&listener, (64, 64));
    peer.paint((64, 64), [250, 250, 250]);
    await_color(&frames, 64, [250, 250, 250]);
    capture.stop_capture().unwrap();
}

#[cfg(feature = "tls")]
mod tls {
    //! Sessions over TLS, with a server whose certificate it signed itself.

    use std::sync::Arc;

    use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
    use rustls::{ServerConfig, ServerConnection, StreamOwned};
    use sha2::{Digest, Sha256};

    use super::*;

    /// A server's end over TLS.
    type Secured = Peer<StreamOwned<ServerConnection, TcpStream>>;

    /// A certificate for the loopback address and what a server shows it with, and its
    /// fingerprint.
    fn certificate() -> (Arc<ServerConfig>, String) {
        certificate_in(None)
    }

    /// [`certificate`], left as PEM in `file` too.
    fn certificate_in(file: Option<&std::path::Path>) -> (Arc<ServerConfig>, String) {
        let made = rcgen::generate_simple_self_signed(["127.0.0.1".to_string()]).unwrap();
        if let Some(file) = file {
            std::fs::write(file, made.cert.pem()).unwrap();
        }
        let der = made.cert.der().clone();
        let fingerprint = Sha256::digest(&der)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(made.signing_key.serialize_der()));
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let config = ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![der], key)
            .unwrap();
        (Arc::new(config), fingerprint)
    }

    fn secure(peer: Peer, config: &Arc<ServerConfig>) -> Secured {
        let tls = ServerConnection::new(config.clone()).unwrap();
        Peer(StreamOwned::new(tls, peer.0))
    }

    /// VeNCrypt's types with a certificate and nothing more, and with a login.
    const NONE: u8 = 4;
    const PLAIN: u8 = 6;

    /// Offer VeNCrypt with a certificate and `kind` beside no authentication, up to the TLS.
    fn offer_vencrypt(peer: &mut Peer, kind: u8) {
        peer.send(b"RFB 003.008\n");
        assert_eq!(peer.take::<12>(), *b"RFB 003.008\n");
        peer.send(&[2, 1, 19]);
        assert_eq!(peer.take(), [19]);
        peer.send(&[0, 2]);
        assert_eq!(peer.take(), [0, 2]);
        peer.send(&[0, 1, 0, 0, 1, kind]);
        assert_eq!(peer.take(), [0, 0, 1, kind]);
        peer.send(&[1]);
    }

    #[test]
    fn a_session_runs_over_vencrypt_with_the_certificate_pinned() {
        let (config, fingerprint) = certificate();
        let (listener, mut settings) = listen("tcp");
        settings.vnc_certificate = fingerprint;
        settings.vnc_username = "me".into();
        settings.vnc_password = Password::new("secret");
        let capture = Arc::new(ScreenCapture::new());
        let (starting, frames) = start(&capture, settings);
        let mut peer = Peer::connected(&listener);
        offer_vencrypt(&mut peer, PLAIN);
        let mut peer = secure(peer, &config);
        assert_eq!(peer.take(), *b"\0\0\0\x02\0\0\0\x06mesecret");
        peer.send(&[0; 4]);
        peer.init((640, 480));
        starting.join().unwrap().unwrap();
        // More than a record each way, while the client's messages are read.
        let raw: Vec<u8> = [10, 200, 30, 0].repeat(640 * 480);
        peer.update([0, 0, 640, 480], 0, &raw);
        await_color(&frames, 640, [30, 200, 10]);
        let text = "long ".repeat(20_000);
        let entries = vec![("text/plain".to_string(), text.clone().into_bytes())];
        capture.set_clipboard(entries).unwrap();
        let (_, heard) = peer.hear_until(|m| matches!(m, Heard::Text(_)));
        assert_eq!(heard, Heard::Text(text.into_bytes()));
        assert!(capture.remote().unwrap().key(0x61, true, None));
        peer.hear_until(|m| matches!(m, Heard::Key(_)));
        capture.stop_capture().unwrap();
    }

    #[test]
    fn a_certificate_nobody_vouches_for_is_refused_with_its_fingerprint() {
        for (scheme, pinned) in [("tcp", ""), ("tcp", "other"), ("wss", "")] {
            let (config, fingerprint) = certificate();
            let (listener, mut settings) = listen(scheme);
            if !pinned.is_empty() {
                settings.vnc_certificate = certificate().1;
            }
            settings.vnc_username = "me".into();
            settings.vnc_password = Password::new("secret");
            let capture = Arc::new(ScreenCapture::new());
            let (starting, _frames) = start(&capture, settings);
            let mut peer = Peer::connected(&listener);
            if scheme == "tcp" {
                offer_vencrypt(&mut peer, PLAIN);
            }
            let mut heard = Vec::new();
            let refused = secure(peer, &config).0.read_to_end(&mut heard);
            assert!(refused.is_err() && heard.is_empty(), "{refused:?}");
            let error = starting.join().unwrap().unwrap_err().to_string();
            let shown = error.replace(':', "").to_lowercase();
            assert!(shown.contains(&fingerprint), "{error}");
        }
    }

    /// Run in a process of its own, where the server's certificate is one the system trusts.
    #[test]
    fn a_session_that_was_encrypted_does_not_go_on_in_the_clear() {
        const TRUSTED: &str = "PIXELFLUX_TEST_TRUSTED";
        let name = "vnc::tests::tls::a_session_that_was_encrypted_does_not_go_on_in_the_clear";
        let Some(trusted) = std::env::var_os(TRUSTED) else {
            let folder = tempfile::tempdir().unwrap();
            let trusted = folder.path().join("root.pem");
            let run = std::process::Command::new(std::env::current_exe().unwrap())
                .args([name, "--exact", "--nocapture"])
                .env(TRUSTED, &trusted)
                .env("SSL_CERT_FILE", &trusted)
                .output()
                .unwrap();
            assert!(run.status.success(), "{run:?}");
            return;
        };
        let (config, _) = certificate_in(Some(std::path::Path::new(&trusted)));
        // With a weak login allowed too, which is for a server that has nothing better.
        for username in ["", "me"] {
            let (listener, mut settings) = listen("tcp");
            settings.vnc_username = username.into();
            settings.vnc_password = Password::new("secret");
            settings.vnc_weak_login = true;
            let capture = Arc::new(ScreenCapture::new());
            let (starting, frames) = start(&capture, settings);
            let session = |rgb| {
                let mut peer = Peer::connected(&listener);
                offer_vencrypt(&mut peer, NONE);
                let mut peer = secure(peer, &config);
                peer.send(&[0; 4]);
                peer.init((64, 64));
                peer.paint((64, 64), rgb);
                await_color(&frames, 64, rgb);
            };
            session([10, 200, 30]);
            starting.join().unwrap().unwrap();
            // The next one is somebody else, who says the server has no encryption.
            for types in [&[1, 1][..], &[2, 2, 1], &[2, 30, 113]] {
                let mut peer = Peer::connected(&listener);
                peer.send(b"RFB 003.008\n");
                assert_eq!(peer.take::<12>(), *b"RFB 003.008\n");
                peer.send(types);
                let mut heard = Vec::new();
                let _ = peer.0.read_to_end(&mut heard);
                assert!(heard.is_empty(), "nothing is picked: {heard:?}");
            }
            session([200, 10, 30]);
            capture.stop_capture().unwrap();
        }
    }

    #[test]
    fn a_pin_of_no_fingerprint_fails_the_start() {
        let (_listener, mut settings) = listen("tcp");
        settings.vnc_certificate = "my certificate".into();
        let capture = Arc::new(ScreenCapture::new());
        let error = start(&capture, settings).0.join().unwrap().unwrap_err();
        assert!(error.to_string().contains("SHA-256"), "{error}");
    }
}

#[test]
fn a_line_the_server_decides_on_comes_ten_times_and_then_once_a_second() {
    let (mut said, start) = (super::Spaced::default(), Instant::now());
    let mut lines = |from: u64, to: u64| {
        let at = |ms| start + Duration::from_millis(ms);
        (from..to).filter(|ms| said.may(at(*ms))).count()
    };
    assert_eq!(lines(0, 1000), 10);
    assert_eq!(lines(1000, 6000), 5);
    assert_eq!(lines(60_000, 60_500), 10, "quiet makes room for as many");
}
